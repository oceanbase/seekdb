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
    BoundParameter, BoundWrite, ColumnRef, Comparison, ComparisonOperator, Expr, Predicate, Var,
};

pub use physical_plan::{PrimaryKeyOperand, PrimaryKeySelection};

pub struct SearchKey<'a> {
    column: &'a Var,
    strategy: Comparison,
    value: &'a Expr,
}

// Dates count days, timestamps count microseconds and crossing the time
// zone boundary requires the session zone. A residual SQL comparison
// cannot recover a matching pair discarded by a raw hash or range probe.
fn needs_calendar_conversion(a: sql_types::Oid, b: sql_types::Oid) -> bool {
    use sql_types::Oid;
    let calendar = |ty| matches!(ty, Oid::DATE | Oid::TIMESTAMP | Oid::TIMESTAMPTZ);
    a != b && (calendar(a) || calendar(b))
}

pub fn signed_key_pair(a: &sql_types::SqlType, b: &sql_types::SqlType) -> bool {
    a.is_signed_integer() && b.is_signed_integer() && !needs_calendar_conversion(a.oid(), b.oid())
}

/// Native key probes rely on the comparison's original ordering. A remapped
/// operator must still execute as a filter, even if its SQL spelling is unchanged.
pub fn key_comparison(operator: ComparisonOperator) -> Option<Comparison> {
    match operator {
        ComparisonOperator::UserComparison(_)
        | ComparisonOperator::NamedComparison { .. }
        | ComparisonOperator::HashedMembership { .. } => None,
        ComparisonOperator::Native(_) | ComparisonOperator::BooleanTest => operator.operation(),
        ComparisonOperator::Catalog(procedure) => {
            use sql_types::postgres::builtins::{operator, OperatorName};
            let original = operator(procedure.operator?)?;
            let OperatorName::Comparison(operation) = original.name else {
                return None;
            };
            if matches!(original.procedure.args(), [a, b] if needs_calendar_conversion(*a, *b)) {
                return None;
            }
            // Enum equality keys use stable member identities, which need
            // not follow the declared order after ALTER TYPE ADD VALUE.
            if original.procedure.args().contains(&sql_types::Oid::ANYENUM)
                && operation != Comparison::Eq
            {
                return None;
            }
            (original.procedure.oid == procedure.oid).then_some(operation)
        }
    }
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

fn primary_access(keys: &[SearchKey<'_>], key_id: Option<u64>) -> PrimaryKeySelection {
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

/// Writes retain their parameterized bounds. Read-only range tightening
/// must not change which rows a mutating statement will visit.
pub struct OptimizedWrite {
    pub statement: BoundWrite,
    pub selection: PrimaryKeySelection,
    pub point: Option<Vec<physical_plan::KeyArgument>>,
}

pub fn optimize_write<'a>(
    statement: BoundWrite,
    keys: impl Iterator<Item = (usize, u64, &'a sql_types::SqlType)>,
) -> OptimizedWrite {
    let mut selection = PrimaryKeySelection::Full;
    let mut point = None;
    if let BoundWrite::Update { filter, .. } | BoundWrite::Delete { filter } = &statement {
        if !filter.is_empty() {
            let mut parts: Vec<_> = keys.collect();
            let primary = match parts.as_slice() {
                [(_, id, ty)] if ty.base_type().is_signed_integer() => Some(*id),
                _ => None,
            };
            selection = primary_access(&search_keys(filter), primary);
            if matches!(selection, PrimaryKeySelection::Full) {
                parts.sort_unstable_by_key(|part| part.0);
                point = crate::physical_planner::access::point_arguments(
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_declined_probe_is_distinct_from_an_error_or_required_index() {
        let scan = |policy| read_access(&[], None, policy, || Ok::<Option<()>, ()>(None));
        assert!(matches!(
            scan(IndexPolicy::Automatic),
            Ok(Some(ScanPath::Base(PrimaryKeySelection::Full)))
        ));
        assert!(matches!(scan(IndexPolicy::ForceIndex), Ok(None)));
        let error = read_access(&[], None, IndexPolicy::Automatic, || {
            Err::<Option<()>, _>("catalog")
        });
        assert!(matches!(error, Err("catalog")));
    }
}
