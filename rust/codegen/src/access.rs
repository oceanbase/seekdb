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
pub(super) use fulltext::{fulltext_search, match_predicate};

use catalog_types::FulltextIndex;
#[cfg(test)]
use charset::TextCollation;
use executor::plan::IndexSearch;
use executor::plan::{PrimaryKeyOperand, PrimaryKeySelection};
use query::{BoundParameter, ColumnRef, Comparison, Expr, Predicate, RelationIndex, Var};
use values::ScalarValue;

pub(super) enum AccessStrategy<I> {
    Base(PrimaryKeySelection),
    Index { storage: I, value: IndexSearch },
    ParallelScan,
    Fulltext { index: FulltextIndex, matched: query::FulltextMatch, output: u64 },
}

/// Index hints after the session resolves their names against the table.
pub(crate) enum IndexPolicy {
    Automatic,
    AllowPrimary,
    ExcludePrimary,
    ForceIndex,
}

/// The catalog callback runs only if a secondary index can affect the choice.
/// A forced index without an eligible lookup produces no plan.
pub(super) fn read_access<I, E>(
    filter: &[Predicate],
    base_key: Option<u64>,
    policy: IndexPolicy,
    find_index: impl FnOnce(u64) -> Result<Option<(I, IndexSearch)>, E>,
) -> Result<Option<AccessStrategy<I>>, E> {
    let base = primary_access(filter, base_key);
    if !matches!(base, PrimaryKeySelection::Full) && matches!(policy, IndexPolicy::Automatic) {
        return Ok(Some(AccessStrategy::Base(base)));
    }
    if let Some(key) = base_key {
        if let Some((storage, value)) = find_index(key)? {
            return Ok(Some(AccessStrategy::Index { storage, value }));
        }
    }
    Ok(match policy {
        IndexPolicy::ForceIndex => None,
        IndexPolicy::ExcludePrimary => Some(AccessStrategy::Base(PrimaryKeySelection::Full)),
        IndexPolicy::Automatic | IndexPolicy::AllowPrimary => Some(AccessStrategy::Base(base)),
    })
}

fn equalities(filter: &[Predicate], id: u64) -> impl Iterator<Item = (&Var, &Expr)> {
    filter
        .iter()
        .filter_map(|predicate| match predicate {
            Predicate::Compare {
                operator: Comparison::Eq,
                left,
                right,
                ..
            } => Some([(left, right), (right, left)]),
            _ => None,
        })
        .flatten()
        .filter_map(move |(column, value)| match column {
            Expr::Column(ColumnRef::Column(column)) if column.catalog_id() == Some(query::CatalogColumnId(id)) => {
                Some((column, value))
            }
            _ => None,
        })
}

fn key_operand(expression: &Expr) -> Option<PrimaryKeyOperand> {
    match expression {
        Expr::SignedInteger { value, .. } => Some(PrimaryKeyOperand::Signed(*value)),
        Expr::Parameter(BoundParameter::Prepare { index, .. } | BoundParameter::Value { index, .. }) =>
            Some(PrimaryKeyOperand::Parameter(*index)),
        _ => None,
    }
}

pub(super) fn primary_access(filter: &[Predicate], key_id: Option<u64>) -> PrimaryKeySelection {
    let Some(id) = key_id else { return PrimaryKeySelection::Full };
    if let Some(key) = equalities(filter, id).find_map(|(_, value)| key_operand(value)) {
        return PrimaryKeySelection::Point(key);
    }
    primary_range(filter, id).unwrap_or(PrimaryKeySelection::Full)
}

fn primary_range(filter: &[Predicate], id: u64) -> Option<PrimaryKeySelection> {
    let primary = |expression: &Expr| {
        matches!(expression, Expr::Column(ColumnRef::Column(column)) if column.catalog_id() == Some(query::CatalogColumnId(id)))
    };
    for predicate in filter {
        if let Predicate::Between { subject, lower, upper, operators: [Comparison::Ge, Comparison::Le], negated: false, .. } = predicate {
            if primary(subject) {
                if let (Some(lower), Some(upper)) = (key_operand(lower), key_operand(upper)) {
                    return Some(PrimaryKeySelection::Range { lower, upper });
                }
            }
        }
    }
    let bound = |direction| filter.iter().find_map(|predicate| match predicate {
        Predicate::Compare { operator, left, right, .. } if *operator == direction && primary(left) =>
            key_operand(right),
        _ => None,
    });
    Some(PrimaryKeySelection::Range {
        lower: bound(Comparison::Ge)?,
        upper: bound(Comparison::Le)?,
    })
}

pub(super) fn index_search_key(
    filter: &[Predicate],
    column_id: u64,
    use_range: bool,
) -> Option<IndexSearch> {
    if let Some(value) = equality_key(filter, column_id) {
        return Some(IndexSearch::Point(value));
    }
    if !use_range {
        return None;
    }
    let column = |expr: &Expr| matches!(expr, Expr::Column(ColumnRef::Column(var))
        if var.catalog_id() == Some(query::CatalogColumnId(column_id)));
    let mut lower = i64::MIN;
    let mut upper = i64::MAX;
    let mut found = false;
    for predicate in filter {
        let Predicate::Compare { operator, left, right, .. } = predicate else { continue };
        let (literal, reversed) = if column(left) {
            (right, false)
        } else if column(right) {
            (left, true)
        } else {
            continue;
        };
        let Some(PrimaryKeyOperand::Signed(value)) = key_operand(literal) else { continue };
        match (operator, reversed) {
            (Comparison::Gt, false) | (Comparison::Lt, true) => lower = lower.max(value.saturating_add(1)),
            (Comparison::Ge, false) | (Comparison::Le, true) => lower = lower.max(value),
            (Comparison::Lt, false) | (Comparison::Gt, true) => upper = upper.min(value.saturating_sub(1)),
            (Comparison::Le, false) | (Comparison::Ge, true) => upper = upper.min(value),
            _ => continue,
        }
        found = true;
    }
    // The executor rechecks the predicates, including strict bounds at
    // either end of the signed key space.
    found.then_some(IndexSearch::SignedRange { lower, upper })
}

fn equality_key(filter: &[Predicate], column_id: u64) -> Option<ScalarValue> {
    equalities(filter, column_id).find_map(|(column, expression)| match expression {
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

pub(super) fn prefix_filter(predicate: &Predicate, width: usize) -> bool {
    fn available(expr: &Expr, width: usize) -> bool {
        match expr {
            Expr::Column(ColumnRef::Column(var)) => var.relation.0 < width,
            Expr::Literal(_) | Expr::SignedInteger { .. } | Expr::Parameter(_) => true,
            Expr::Call { function: query::Function::Cast | query::Function::AssignmentCast, operands, .. } =>
                operands.iter().all(|v| available(v, width)),
            _ => false,
        }
    }
    matches!(predicate, Predicate::Compare { left, right, .. }
        if available(left, width) && available(right, width))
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

fn join_equality(condition: &Predicate, inner: RelationIndex) -> Option<(Var, u64)> {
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
            && !(oid_key(outer_key) && oid_key(inner_key)))
    {
        return None;
    }
    let inner_column = inner_key.catalog_id()?;
    // Only the resolved equality operation permits an exact key probe.
    (*operator == Comparison::Eq).then_some((outer_key.clone(), inner_column.0))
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
                operator: Comparison::Eq,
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
            index_search_key(&[predicate], 17, false)
        };
        assert!(lookup(TextCollation::C).is_none());
    }
}
