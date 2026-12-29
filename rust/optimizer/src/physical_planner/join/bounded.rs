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

//! Choose a hash build or a single-pass or buffered loop on a small pair.
use super::super::search::{Alternatives, Step};
use crate::path::{Cost, Estimate};
use crate::physical_planner::cost;
use crate::{LogicalOperator, Statistics, access};
use query::{ColumnRef, Expr, JoinKind, Predicate};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Left,
    Right,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Rescan {
    Empty,
    Filtered,
    Memoize(super::Cache),
    Scan,
    Materialize,
}

pub enum JoinStrategy {
    AntiExtension,
    Values(sql_types::Oid),
    GroupMerge(Box<crate::physical_planner::aggregate::GroupMerge>),
    Singleton(Box<super::Singleton>),
    Window(super::window::WindowJoin),
    Record {outer:super::Field,inner:super::Field},
    Merge(super::MergeKeys),
    ConstantFull(bool),
    Equality(Box<super::equality::Equality>),
    HashOn { build: Side, keys: Vec<(query::Var, query::Var)> },
    Catalog(Box<super::catalog::CatalogJoin>),
    Partitioned(Box<super::fractional::PartitionJoin>),
    Parameterized(Box<super::Parameterized>),
    Hash { build: Side, keys: Vec<(u64, u64)> },
    Loop { driver: Side, inner: Rescan },
}

fn hash(build_left: bool, left: Vec<u64>, right: Vec<u64>) -> JoinStrategy {
    JoinStrategy::Hash {
        build: if build_left { Side::Left } else { Side::Right },
        keys: left.into_iter().zip(right).collect(),
    }
}

fn group_count<C: Statistics>(
    input: &LogicalOperator<'_>,
    catalog: &C,
) -> Result<Option<f32>, C::Error> {
    let (source, fields) = match input {
        LogicalOperator::Distinct {
            input, prefix: 0, ..
        } => {
            let LogicalOperator::Project { input, columns, .. } = &**input else {
                return Ok(None);
            };
            (input, columns)
        }
        LogicalOperator::Aggregate {
            input,
            columns,
            keys,
            sets,
            having,
            ..
        } if keys.len() == 1 && sets.is_empty() && having.is_empty() => (input, columns),
        _ => return Ok(None),
    };
    let (
        LogicalOperator::Scan {
            table, lock: None, ..
        },
        [field],
    ) = (&**source, fields.as_slice())
    else {
        return Ok(None);
    };
    let Expr::Column(ColumnRef::Column(v)) = &field.expression else {
        return Ok(None);
    };
    let Some(id) = v.catalog_id() else {
        return Ok(None);
    };
    catalog.estimated_groups(table, id.0)
}

fn choose<C: Statistics>(
    catalog: &C,
    left: &LogicalOperator<'_>,
    right: &LogicalOperator<'_>,
    kind: JoinKind,
    on: &[Predicate],
    filters: &[Predicate],
) -> Result<Option<Alternatives>, C::Error> {
    let LogicalOperator::Scan {
        table: a,
        lock: None,
        ..
    } = left
    else {
        return Ok(None);
    };
    let methods = catalog.join_methods();
    if a.sampling.is_some()
        || a.index_hints.is_some()
        || !methods.nested_loop
        || !methods.hash
        || !on.iter().all(Predicate::is_immutable)
        || !matches!(
            kind,
            JoinKind::Inner | JoinKind::Left | JoinKind::Right | JoinKind::Full
        )
    {
        return Ok(None);
    }
    let Some(l) = catalog
        .estimated_rows(a)?
        .filter(|n| cost::cheap_rescan(*n))
    else {
        return Ok(None);
    };
    if let LogicalOperator::Inline {
        input,
        lateral: false,
        ..
    } = right
    {
        if kind == JoinKind::Inner
            && filters.is_empty()
            && l > 1.
            && matches!(
                on,
                [Predicate::Compare {
                    left: Expr::Column(_),
                    right: Expr::Column(_),
                    ..
                }]
            )
            && group_count(input, catalog)?.is_some_and(|n| n <= 1.)
        {
            return Ok(Some(Alternatives::rule(Step::join(JoinStrategy::Loop {
                driver: Side::Right,
                inner: Rescan::Scan,
            }))));
        }
        return Ok(None);
    }
    let Some((inner, b)) = crate::logical_plan::logical_scan(right) else {
        return Ok(None);
    };
    let Some(r) = catalog
        .estimated_rows(b)?
        .filter(|n| cost::cheap_rescan(*n))
    else {
        return Ok(None);
    };
    let mut lhs = Vec::new();
    let mut rhs = Vec::new();
    for test in on {
        if let Some((v, id)) = access::join_equality(test, inner) {
            if v.column_type.sql_type.builtin() != Some(sql_types::Oid::INT4) {
                return Ok(None);
            }
            let Some(key) = v.catalog_id() else {
                return Ok(None);
            };
            lhs.push(key.0);
            rhs.push(id);
        }
    }
    if !filters.is_empty() {
        if r <= 1.
            && !lhs.is_empty()
            && matches!(kind, JoinKind::Inner | JoinKind::Left)
            && filters
                .iter()
                .all(|p| p.is_immutable() && super::placement::prefix_filter(p, 1))
        {
            return Ok(Some(Alternatives::rule(Step::join(JoinStrategy::Loop {
                driver: Side::Left,
                inner: Rescan::Scan,
            }))));
        }
        return Ok(None);
    }
    if kind == JoinKind::Inner && (l <= 1. || r <= 1.) {
        return Ok(Some(Alternatives::rule(Step::join(JoinStrategy::Loop {
            driver: if r < l { Side::Right } else { Side::Left },
            inner: Rescan::Scan,
        }))));
    }
    if lhs.is_empty() {
        return Ok(
            (kind == JoinKind::Inner && l > 1. && l >= r).then_some(Alternatives::rule(
                Step::join(JoinStrategy::Loop {
                    driver: Side::Left,
                    inner: Rescan::Materialize,
                }),
            )),
        );
    }
    // A unique build avoids chains of duplicate matches. Prefer it
    // when the two build costs are close, otherwise keep the smaller hash.
    let build_left = match kind {
        // At equal cost probe the preserved side, avoiding a build-side
        // match bitmap. Otherwise keep the smaller input in memory.
        JoinKind::Left => l < r,
        JoinKind::Right => l <= r,
        _ if l <= 2. * r && r <= 2. * l => {
            let unique = |t, cols: &[u64]| -> Result<bool, C::Error> {
                if let [col] = cols {
                    catalog.strict_join_key(t, *col)
                } else {
                    Ok(catalog.grouping_key(t, cols)?.is_some())
                }
            };
            match (unique(a, &lhs)?, unique(b, &rhs)?) {
                (true, false) => true,
                (false, true) => false,
                _ => l < r,
            }
        }
        _ => l < r,
    };
    // With a unique inner key a LEFT join produces exactly one row per
    // outer row, even when the key is NULL. Compare the two right-build
    // alternatives only when all ON terms are equality keys. Keep every
    // predicate at execution time regardless of the estimates.
    if kind == JoinKind::Left
        && !build_left
        && l > 1.0
        && rhs.len() == on.len()
        && catalog.strict_join_columns(b, &rhs)?
    {
        if let (Some(slots), Some(limit)) = (catalog.scan_width(b), catalog.work_mem_bytes()) {
            let payload = catalog.estimated_payload(b)?;
            if cost::fits_buffer(r, payload, slots, limit, catalog.join_buffer_bytes()) {
                let (nested_cost, hash_cost) = cost::unique_join_costs(
                    l,
                    r,
                    catalog.estimated_payload(a)?,
                    payload,
                    rhs.len(),
                );
                let rows = f64::from(l);
                // Prefer a buffered loop within the standard one percent
                // tolerance. Both alternatives use these exact inputs.
                return Ok(Some(Alternatives::Pair {
                    first: (
                        Step::join(JoinStrategy::Loop {
                            driver: Side::Left,
                            inner: Rescan::Materialize,
                        }),
                        Cost::Estimated {
                            startup: 0.,
                            total: Estimate {
                                rows,
                                cost: nested_cost,
                            },
                        },
                    ),
                    second: (
                        Step::join(hash(build_left, lhs, rhs)),
                        Cost::Estimated {
                            startup: 0.,
                            total: Estimate {
                                rows,
                                cost: hash_cost,
                            },
                        },
                    ),
                    tolerance: 1.01,
                }));
            }
        }
    }
    Ok(Some(Alternatives::rule(Step::join(hash(
        build_left, lhs, rhs,
    )))))
}

/// Only a complete query block supplies all its restrictions. Prefixes
/// of a larger join do not inherit the enclosing block's filter.
pub(crate) fn select<C: Statistics>(
    catalog: &C,
    node: &LogicalOperator<'_>,
) -> Result<Option<Alternatives>, C::Error> {
    use LogicalOperator::*;
    let input = match node {
        Project { input, .. } | Aggregate { input, .. } | Window { input, .. } => input,
        _ => return Ok(None),
    };
    let (join, filters): (_, &[Predicate]) = match input.as_ref() {
        Filter { input, predicates } => (input.as_ref(), predicates),
        input => (input, &[]),
    };
    let Join {
        left,
        right,
        kind,
        conditions,
        on_probes,
        ..
    } = join
    else {
        return Ok(None);
    };
    if !on_probes.is_empty() {
        return Ok(None);
    }
    let combined;
    let (driver, filters) = match left.as_ref() {
        Filter { input, predicates } if filters.is_empty() => {
            (input.as_ref(), predicates.as_slice())
        }
        Filter { input, predicates } => {
            combined = [filters, predicates.as_slice()].concat();
            (input.as_ref(), combined.as_slice())
        }
        driver => (driver, filters),
    };
    choose(catalog, driver, right, *kind, conditions, filters)
}
