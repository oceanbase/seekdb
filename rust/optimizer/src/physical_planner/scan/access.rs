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

//! Derive storage bounds without discarding residual filters.

use query::{
    BoundParameter, BoundWrite, ColumnRef, Comparison, Expr, Predicate, RelationIndex, Var,
};

pub use query::{key_comparison, signed_key_pair};
pub use values::{PrimaryKeyOperand, PrimaryKeySelection};

pub struct SearchKey<'a> {
    column: &'a Var,
    strategy: Comparison,
    value: &'a Expr,
}

/// Keep the original predicates on the plan for rechecking.
pub fn search_keys(filter: &[Predicate]) -> Vec<SearchKey<'_>> {
    let mut keys = Vec::new();
    for predicate in filter {
        match predicate {
            Predicate::Compare {
                operator,
                left,
                right,
                ..
            } => {
                let Some(strategy) = key_comparison(*operator) else {
                    continue;
                };
                if let Expr::Column(ColumnRef::Column(column)) = left {
                    keys.push(SearchKey {
                        column,
                        strategy,
                        value: right,
                    });
                }
                if let Expr::Column(ColumnRef::Column(column)) = right {
                    let strategy = match strategy {
                        Comparison::Ge => Comparison::Le,
                        Comparison::Gt => Comparison::Lt,
                        Comparison::Le => Comparison::Ge,
                        Comparison::Lt => Comparison::Gt,
                        other => other,
                    };
                    keys.push(SearchKey {
                        column,
                        strategy,
                        value: left,
                    });
                }
            }
            Predicate::Between {
                subject: Expr::Column(ColumnRef::Column(column)),
                lower,
                upper,
                operators,
                negated: false,
                ..
            } => {
                for (comparison, value) in operators.iter().zip([lower, upper]) {
                    if comparison.cast.is_some() {
                        continue;
                    }
                    if let Some(strategy) = key_comparison(comparison.operator) {
                        keys.push(SearchKey {
                            column,
                            strategy,
                            value,
                        });
                    }
                }
            }
            _ => {}
        }
    }
    keys
}

pub fn matching_keys<'a>(
    keys: &'a [SearchKey<'a>],
    id: u64,
    strategy: Comparison,
) -> impl Iterator<Item = (&'a Var, &'a Expr)> {
    keys.iter()
        .filter(move |key| {
            key.strategy == strategy && key.column.catalog_id() == Some(query::CatalogColumnId(id))
        })
        .map(|key| (key.column, key.value))
}

fn key_operand(expression: &Expr) -> Option<PrimaryKeyOperand> {
    match expression {
        Expr::SignedInteger { value, .. } => Some(PrimaryKeyOperand::Signed(*value)),
        Expr::Parameter(
            BoundParameter::Prepare { index, .. } | BoundParameter::Value { index, .. },
        ) => Some(PrimaryKeyOperand::Parameter(*index)),
        _ => None,
    }
}

pub(super) fn primary_access(keys: &[SearchKey<'_>], key_id: Option<u64>) -> PrimaryKeySelection {
    use std::ops::Bound::{Excluded, Included, Unbounded};
    let Some(id) = key_id else {
        return PrimaryKeySelection::Full;
    };
    let operand =
        |strategy| matching_keys(keys, id, strategy).find_map(|(_, value)| key_operand(value));
    if let Some(key) = operand(Comparison::Eq) {
        return PrimaryKeySelection::Point(key);
    }
    // One candidate per side suffices. All predicates, including competing
    // bounds that depend on parameters, remain on the filter.
    let bound = |strict, inclusive| {
        operand(strict)
            .map(Excluded)
            .or_else(|| operand(inclusive).map(Included))
            .unwrap_or(Unbounded)
    };
    let lower = bound(Comparison::Gt, Comparison::Ge);
    let upper = bound(Comparison::Lt, Comparison::Le);
    match (lower, upper) {
        (Unbounded, Unbounded) => PrimaryKeySelection::Full,
        (lower, upper) => PrimaryKeySelection::Range { lower, upper },
    }
}

/// Bind a complete equality key once per execution. The original clauses
/// still run against the fetched row. Never evaluate volatile or row-dependent
/// expressions while planning, even for missing keys.
pub fn point_arguments<'a>(
    filter: &[Predicate], columns: impl IntoIterator<Item = (u64, &'a sql_types::SqlType)>,
) -> Option<Vec<values::KeyArgument>> {
    use values::KeyArgument;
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
                    crate::logical_optimizer::constant_value(value).map(KeyArgument::Value),
                _ => None,
            }
        })
    }).collect::<Option<Vec<_>>>()?;
    (!args.is_empty()).then_some(args)
}

/// Writes retain their parameterized bounds. Read-only range tightening
/// must not change which rows a mutating statement will visit.
pub struct OptimizedWrite {
    pub statement: BoundWrite,
    pub selection: PrimaryKeySelection,
    pub point: Option<Vec<values::KeyArgument>>,
}

pub fn optimize_write<'a>(
    statement: BoundWrite,
    keys: impl Iterator<Item = (usize, u64, &'a sql_types::SqlType)>,
) -> OptimizedWrite {
    let mut selection = PrimaryKeySelection::Full;
    let mut point = None;
    if let Some(filter) = statement.filter() {
        if !filter.is_empty() {
            let mut parts: Vec<_> = keys.collect();
            let primary = match parts.as_slice() {
                [(_, id, ty)] if ty.base_type().is_signed_integer() => Some(*id),
                _ => None,
            };
            selection = primary_access(&search_keys(filter), primary);
            if matches!(selection, PrimaryKeySelection::Full) {
                parts.sort_unstable_by_key(|part| part.0);
                point = point_arguments(
                    filter,
                    parts.into_iter().map(|(_, id, ty)| (id, ty)),
                );
            }
        }
    }
    OptimizedWrite {
        statement,
        selection,
        point,
    }
}

/// The catalog owns the concrete index handle and its search argument.
/// The physical planner only decides which path to use.
pub enum ScanPath<I> {
    Base(PrimaryKeySelection),
    Index(I),
}

/// Index hints after the session resolves their names against the table.
pub enum IndexPolicy {
    Automatic,
    AllowPrimary,
    ExcludePrimary,
    ForceIndex,
}

/// The catalog callback runs only if a secondary index can affect the choice.
/// A forced index without an eligible lookup produces no plan.
pub fn read_access<I, E>(
    filter: &[SearchKey<'_>],
    base_key: Option<u64>,
    policy: IndexPolicy,
    find_index: impl FnOnce() -> Result<Option<I>, E>,
) -> Result<Option<ScanPath<I>>, E> {
    let base = primary_access(filter, base_key);
    if matches!(policy, IndexPolicy::Automatic) {
        // A range can cover almost the whole table. Keep an equality
        // probe on another column eligible even with a primary bound.
        let prefer_base = match base {
            PrimaryKeySelection::Point(_) => true,
            PrimaryKeySelection::Range { .. } => {
                !filter.iter().any(|key| key.strategy == Comparison::Eq)
            }
            PrimaryKeySelection::Full => false,
        };
        if prefer_base {
            return Ok(Some(ScanPath::Base(base)));
        }
    }
    if let Some(index) = find_index()? {
        return Ok(Some(ScanPath::Index(index)));
    }
    Ok(match policy {
        IndexPolicy::ForceIndex => None,
        IndexPolicy::ExcludePrimary => Some(ScanPath::Base(PrimaryKeySelection::Full)),
        IndexPolicy::Automatic | IndexPolicy::AllowPrimary => Some(ScanPath::Base(base)),
    })
}

pub fn signed_range(filter: &[SearchKey<'_>], column_id: u64) -> Option<(i64, i64)> {
    let mut lower = i64::MIN;
    let mut upper = i64::MAX;
    let mut found = false;
    for key in filter {
        if key.column.catalog_id() != Some(query::CatalogColumnId(column_id)) {
            continue;
        }
        let Some(PrimaryKeyOperand::Signed(value)) = key_operand(key.value) else {
            continue;
        };
        match key.strategy {
            Comparison::Gt => lower = lower.max(value.saturating_add(1)),
            Comparison::Ge => lower = lower.max(value),
            Comparison::Lt => upper = upper.min(value.saturating_sub(1)),
            Comparison::Le => upper = upper.min(value),
            _ => continue,
        }
        found = true;
    }
    // The executor rechecks the predicates, including strict bounds at
    // either end of the signed key space.
    found.then_some((lower, upper))
}

pub fn join_keys(condition: &Predicate, inner: RelationIndex) -> Option<(Vec<Var>, u64)> {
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

pub fn join_equality(condition: &Predicate, inner: RelationIndex) -> Option<(Var, u64)> {
    equality_keys(condition, inner, false)
}

// Hash keys are normalized to signed i64 on both sides. An index probe
// would instead have to check the storage type's bounds before narrowing.
pub fn hash_equality(condition: &Predicate, inner: RelationIndex) -> Option<(Var, u64)> {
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
            Some(Oid::OID | Oid::REGPROC | Oid::REGPROCEDURE | Oid::REGOPERATOR
                | Oid::REGOPER | Oid::REGCOLLATION | Oid::REGDATABASE | Oid::REGDICTIONARY))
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

use super::IndexKey;
use values::ScalarValue;
pub fn index_search_key(
    filter: &[SearchKey<'_>],
    column_id: u64,
    use_range: bool,
) -> Option<IndexKey> {
    if let Some(value) = equality_key(filter, column_id) {
        return Some(IndexKey::Point(value));
    }
    if !use_range {
        return None;
    }
    let (lower, upper) = signed_range(filter, column_id)?;
    Some(IndexKey::SignedRange { lower, upper })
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
