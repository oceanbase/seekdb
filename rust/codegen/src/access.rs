// Copyright (c) 2026 OceanBase.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Choose storage access for bound predicates and join keys.

mod fulltext;
mod intervals;
pub use intervals::integer_intervals;
pub(super) use fulltext::{fulltext_search, match_predicate};

use catalog_types::FulltextIndex;
#[cfg(test)]
use charset::TextCollation;
use executor::plan::IndexSearch;
use executor::plan::PrimaryKeySelection;
#[cfg(test)]
use query::ComparisonOperator;
use query::{BoundParameter, ColumnRef, Comparison, Expr, Predicate, RelationIndex, Var};
use values::ScalarValue;

pub(super) enum AccessStrategy<I> {
    Base(PrimaryKeySelection),
    Point(Vec<executor::plan::KeyArgument>),
    Index { storage: I, value: IndexSearch },
    ParallelScan,
    Fulltext { index: FulltextIndex, matched: query::FulltextMatch, output: u64 },
}

pub(super) use optimizer::access::{IndexPolicy, search_keys};
use optimizer::access::{matching_keys, SearchKey};
/// Select a single cross-input integer key from a conjunction above a
/// joined prefix. Any other tests must be rechecked before marking a hit.
pub fn full_hash_clause(conditions: &[Predicate], right_range: usize) -> Option<(usize, &Expr, &Expr)> {
    if conditions.len() < 2 || right_range < 2 {
        return None;
    }
    let mut candidates = conditions.iter().enumerate().filter_map(|(i, p)| {
        let Predicate::Compare { left, right, operator, .. } = p else { return None };
        let (Expr::Column(ColumnRef::Column(x)), Expr::Column(ColumnRef::Column(y))) = (left, right)
            else { return None };
        if key_comparison(*operator) != Some(Comparison::Eq)
            || !left.sql_type()?.is_signed_integer() || !right.sql_type()?.is_signed_integer() {
            return None;
        }
        if x.relation.0 < right_range && y.relation.0 == right_range {
            Some((i, left, right))
        } else if y.relation.0 < right_range && x.relation.0 == right_range {
            Some((i, right, left))
        } else {
            None
        }
    });
    let key = candidates.next()?;
    candidates.next().is_none().then_some(key)
}

pub use optimizer::access::key_comparison;
pub(super) use optimizer::access::signed_key_pair;

/// Bind a complete equality key once per execution. The original clauses
/// still run against the fetched row. Never evaluate volatile or row-dependent
/// expressions while planning, even for missing keys.
pub(super) fn point_arguments<'a>(
    filter: &[Predicate], columns: impl IntoIterator<Item = (u64, &'a sql_types::SqlType)>,
) -> Option<Vec<executor::plan::KeyArgument>> {
    use executor::plan::KeyArgument;
    let keys = search_keys(filter);
    let args = columns.into_iter().map(|(id, ty)| {
        matching_keys(&keys, id, Comparison::Eq).find_map(|(_, value)| {
            let other = value.sql_type()?;
            if other.oid() != ty.oid() && !signed_key_pair(ty, &other) { return None; }
            match value {
                Expr::Parameter(BoundParameter::Prepare { index, .. } | BoundParameter::Value { index, .. }) =>
                    Some(KeyArgument::Parameter(*index)),
                _ if !value.depends_on_row() && !value.uses_parameter()
                    && !value.exceeds_volatility(sql_types::postgres::routines::Volatility::Immutable) =>
                    crate::row_expression(value, &[]).ok()?.evaluate(&[]).ok().map(KeyArgument::Value),
                _ => None,
            }
        })
    }).collect::<Option<Vec<_>>>()?;
    (!args.is_empty()).then_some(args)
}

pub(super) fn index_search_key(
    filter: &[SearchKey<'_>],
    column_id: u64,
    use_range: bool,
) -> Option<IndexSearch> {
    if let Some(value) = equality_key(filter, column_id) {
        return Some(IndexSearch::Point(value));
    }
    if !use_range {
        return None;
    }
    let (lower, upper) = optimizer::access::signed_range(filter, column_id)?;
    Some(IndexSearch::SignedRange { lower, upper })
}

fn equality_key(filter: &[SearchKey<'_>], column_id: u64) -> Option<ScalarValue> {
    matching_keys(filter, column_id, Comparison::Eq).find_map(|(column, expression)| match expression {
        Expr::SignedInteger { value, .. }
            if column.column_type.sql_type.is_signed_integer() => {
            let value = ScalarValue::bigint(*value);
            value.validate_type(&column.column_type.sql_type).ok()?;
            Some(value)
        }
        Expr::Literal(literal)
            if column.column_type.sql_type.oid() == sql_types::Oid::NAME
                && matches!(literal.form, query::LiteralForm::Text) =>
        {
            ScalarValue::from_bytes(&column.column_type.sql_type, &literal.bytes).ok()
        }
        _ => None,
    })
}

/// Keep single-input operators together, including all arms of an OR. A view remains an
/// independent source, so its own quals run before any outer restriction.
pub(super) fn local_operator(predicate: &Predicate, slot: usize) -> bool {
    fn local(expr: &Expr, slot: usize) -> bool {
        match expr {
            Expr::Collate { value, .. } => local(value, slot),
            Expr::Column(ColumnRef::Column(var)) => var.relation.0 == slot,
            Expr::Null | Expr::Literal(_) | Expr::SignedInteger { .. } => true,
            Expr::Call { operands, .. } => operands.iter().all(|e| local(e, slot)),
            _ => false,
        }
    }
    let operator = |expr: &Expr| {
        let Expr::Call { function, .. } = expr else { return false };
        let movable = match function {
            query::Function::Sql { operator: Some(_), .. } =>
                !expr.exceeds_volatility(sql_types::postgres::routines::Volatility::Immutable),
            query::Function::Procedure(proc) if proc.operator.is_some() =>
                proc.volatility == sql_types::postgres::routines::Volatility::Immutable && !expr.is_volatile(),
            _ => false,
        };
        movable && expr.depends_on_row() && local(expr, slot)
    };
    match predicate {
        Predicate::Truth(expr) => operator(expr),
        Predicate::Logical { operator: query::LogicalOperator::Or, operands } =>
            !operands.is_empty() && operands.iter().all(operator),
        _ => false,
    }
}

pub(super) fn selective_outer(filters: &[Predicate], columns: &[u64], key: usize) -> bool {
    let mut selective = false;
    for predicate in filters {
        if matches!(predicate, Predicate::Exists { negated: false, .. }) { continue; }
        let Predicate::Compare { operator, left: Expr::Column(ColumnRef::Column(var)), right, .. } = predicate
            else { return false };
        let literal = match right {
            Expr::SignedInteger { .. } => true,
            Expr::Call { function: query::Function::Cast | query::Function::CatalogCast { .. },
                operands, return_type, .. } if return_type.is_floating() =>
                matches!(operands.as_ref(), [Expr::SignedInteger { .. }]),
            _ => false,
        };
        let Some(op) = key_comparison(*operator) else { return false };
        if !literal || var.relation.0 != 0 { return false; }
        if op == Comparison::Eq {
            if var.catalog_id().is_none_or(|id| Some(&id.0) == columns.get(key)) { return false; }
            selective = true;
        }
    }
    selective
}

pub(super) fn prefix_filter(predicate: &Predicate, width: usize) -> bool {
    fn available(expr: &Expr, width: usize) -> bool {
        match expr {
            Expr::Column(ColumnRef::Column(var)) => var.relation.0 < width,
            Expr::Literal(_) | Expr::SignedInteger { .. } | Expr::Parameter(_) => true,
            Expr::Call { function: query::Function::Cast | query::Function::AssignmentCast, operands, .. }
            | Expr::Coalesce { operands, .. } => operands.iter().all(|v| available(v, width)),
            _ => false,
        }
    }
    (width == 1 && local_operator(predicate, 0)) || matches!(predicate, Predicate::Compare { left, right, .. }
        if available(left, width) && available(right, width))
}

/// An integer attribute of an anonymous result row can use the same
/// equality semantics as a signed table key. Keep the full ON test too.
pub(super) fn record_keys(
    condition: &Predicate, inner: RelationIndex, slots: &[Vec<u64>],
) -> Option<(executor::plan::RecordKey, executor::plan::RecordKey)> {
    let Predicate::Compare { operator, left, right, .. } = condition else { return None };
    if key_comparison(*operator) != Some(Comparison::Eq) { return None; }
    let field = |expr: &Expr| {
        let Expr::Call { function: query::Function::Field(index), operands, return_type, .. } = expr else { return None };
        let [Expr::Column(ColumnRef::Column(var))] = operands.as_ref() else { return None };
        let query::ColumnIdentity::Output(column) = var.identity else { return None };
        let (_, ty) = var.column_type.sql_type.record_fields()?.get(*index)?;
        if ty != return_type || !ty.is_signed_integer() { return None; }
        Some((var.relation, executor::plan::RecordKey {
            input: scalar::InputSlot(column.0), field: *index, ty: ty.oid(),
        }))
    };
    let (a,b) = (field(left)?, field(right)?);
    let ((rel, mut lhs), (rhs_rel, rhs)) = if a.0 == inner { (b, a) } else { (a, b) };
    if rhs_rel != inner || rel.0 >= inner.0 || lhs.input.0 >= slots.get(rel.0)?.len() { return None; }
    lhs.input.0 += slots[..rel.0].iter().map(Vec::len).sum::<usize>();
    Some((lhs, rhs))
}

pub(super) fn join_keys(condition: &Predicate, inner: RelationIndex) -> Option<(Vec<Var>, u64)> {
    // Every branch must probe the same attribute. Bound the number of ranges
    // merged per outer row; wider disjunctions keep their normal scan.
    fn collect(condition: &Predicate, inner: RelationIndex, keys: &mut Vec<Var>) -> Option<u64> {
        if let Predicate::Logical { operator: query::LogicalOperator::Or, operands } = condition {
            let mut column = None;
            for operand in operands {
                let Expr::Predicate(branch) = operand else { return None };
                let id = collect(branch, inner, keys)?;
                if column.replace(id).is_some_and(|prior| prior != id) {
                    return None;
                }
            }
            return column;
        }
        if keys.len() >= 16 {
            return None;
        }
        let (outer, id) = join_equality(condition, inner)?;
        keys.push(outer);
        Some(id)
    }
    let mut keys = Vec::new();
    let id = collect(condition, inner, &mut keys)?;
    Some((keys, id))
}

pub(super) fn join_equality(condition: &Predicate, inner: RelationIndex) -> Option<(Var, u64)> {
    equality_keys(condition, inner, false)
}

// Hash keys are normalized to signed i64 on both sides. An index probe
// would instead have to check the storage type's bounds before narrowing.
pub(super) fn hash_equality(condition: &Predicate, inner: RelationIndex) -> Option<(Var, u64)> {
    equality_keys(condition, inner, true)
}

fn equality_keys(condition: &Predicate, inner: RelationIndex, widen: bool) -> Option<(Var, u64)> {
    let Predicate::Compare {
        operator,
        left: Expr::Column(ColumnRef::Column(left)),
        right: Expr::Column(ColumnRef::Column(right)),
        ..
    } = condition
    else {
        return None;
    };
    let (outer_key, inner_key) = if left.relation != inner {
        (left, right)
    } else {
        (right, left)
    };
    // PostgreSQL resolves regproc and related identifiers through OID
    // equality. Their physical key is the same integer. Keep the bound
    // predicate as a residual check, as for same-type lookups.
    let oid_key = |var: &Var| {
        use sql_types::Oid;
        matches!(var.column_type.sql_type.builtin(),
            Some(Oid::OID | Oid::REGPROC | Oid::REGPROCEDURE | Oid::REGOPERATOR))
    };
    if outer_key.relation.0 >= inner.0
        || inner_key.relation != inner
        || (outer_key.column_type.sql_type != inner_key.column_type.sql_type
            && !(widen && signed_key_pair(&outer_key.column_type.sql_type, &inner_key.column_type.sql_type))
            && !(oid_key(outer_key) && oid_key(inner_key)))
    {
        return None;
    }
    let inner_column = inner_key.catalog_id()?;
    // Only the resolved equality operation permits an exact key probe.
    (key_comparison(*operator) == Some(Comparison::Eq)).then_some((outer_key.clone(), inner_column.0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use query::{Literal, LiteralForm, CatalogColumnId, ColumnIdentity, ComparisonType};

    #[test]
    fn native_index_lookup_rejects_text_even_with_the_default_collation() {
        let lookup = |rule: TextCollation| {
            let column_type =
                sql_types::ColumnDesc::new(sql_types::SqlType::varchar(12, rule), false);
            let predicate = Predicate::Compare {
                operator: ComparisonOperator::Native(Comparison::Eq),
                comparison_type: ComparisonType::Text(rule),
                left: Expr::Column(ColumnRef::Column(Var {
                    relation: RelationIndex(0),
                    identity: ColumnIdentity::Catalog(CatalogColumnId(17)),
                    column_type: column_type.clone(),
                    width: catalog_types::ColumnWidth::Default,
                    generated: false,
                })),
                right: Expr::Literal(Box::new(Literal {
                    bytes: "É".as_bytes().into(),
                    return_type: column_type.sql_type,
                    form: LiteralForm::Text,
                })),
            };
            let predicates = [predicate];
            let keys = search_keys(&predicates);
            index_search_key(&keys, 17, false)
        };
        assert!(lookup(TextCollation::C).is_none());
    }
}
