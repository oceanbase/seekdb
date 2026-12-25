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

//! Parameter-sensitive equality scans. The session owns cache policy
//! and snapshot access. Only the optimizer selects and installs a path.

use physical_plan::{
    IndexSearch, Operator, PrimaryKeySelection, PrimaryScan, ScanAccess, TupleSearch,
};
use query::{BoundParameter, ColumnRef, Comparison, Expr, Predicate};
use values::ScalarValue;

pub struct Equality {
    column: u64,
    parameter: usize,
}

impl Equality {
    pub fn capture(q: &query::Query<'_>) -> Option<Self> {
        let [query::RangeTableEntry::Table(_)] = q.relations.as_slice() else {
            return None;
        };
        let [Predicate::Compare {
            left,
            right,
            operator,
            ..
        }] = q.filter.as_slice()
        else {
            return None;
        };
        if crate::access::key_comparison(*operator) != Some(Comparison::Eq)
            || !left.sql_type()?.is_signed_integer()
            || left.sql_type() != right.sql_type()
        {
            return None;
        }
        let Expr::Column(ColumnRef::Column(var)) = left else {
            return None;
        };
        let Expr::Parameter(
            BoundParameter::Prepare { index, .. } | BoundParameter::Value { index, .. },
        ) = right
        else {
            return None;
        };
        Some(Self {
            column: var.catalog_id()?.0,
            parameter: *index,
        })
    }
}

fn simple_scan<T, I>(
    node: &mut Operator<T, I>,
    aggregate: bool,
) -> Option<(&T, &mut ScanAccess<I>)> {
    match node {
        Operator::Aggregate { input, keys, .. } if keys.is_empty() && !aggregate => {
            simple_scan(input, true)
        }
        Operator::Projection { input, .. } | Operator::Filter { input, .. } => {
            simple_scan(input, aggregate)
        }
        Operator::Scan {
            table,
            access: path @ ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Full)),
        } => Some((table, path)),
        _ => None,
    }
}

// Model 128 narrow tuples per page plus per-row CPU and one equality test.
pub fn sequential_cost(rows: f64) -> f64 {
    (rows / 128.0).ceil() + rows * 0.0125
}

/// Stop reading once a frequent key can no longer justify a custom scan.
pub const PROBE_LIMIT: usize = 128;

pub struct Estimate<I> {
    pub rows: f64,
    pub random_page_cost: f64,
    pub probe: Option<(I, usize, ScalarValue)>,
}

impl Equality {
    /// The callback may decline when cache policy prefers a generic plan
    /// or the relation cannot be sampled on the statement snapshot.
    pub fn choose<T, I, E>(
        self,
        plan: &mut crate::OptimizedPlan<'_, T, I>,
        estimate: impl FnOnce(&T, u64, usize, Option<&[usize]>) -> Result<Option<Estimate<I>>, E>,
    ) -> Result<Option<f64>, E> {
        let slots = plan.root.scan_slots();
        let Some((table, path)) = simple_scan(&mut plan.root, false) else {
            return Ok(None);
        };
        let Some(sample) = estimate(table, self.column, self.parameter, slots.as_deref())? else {
            return Ok(None);
        };
        let sequential = sequential_cost(sample.rows);
        if let Some((index, hits, value)) = sample.probe {
            let probe = sample.random_page_cost + hits as f64 * 0.025;
            if hits < PROBE_LIMIT && probe < sequential {
                *path = ScanAccess::Secondary {
                    index,
                    key: IndexSearch::Tuple(TupleSearch {
                        heap: None,
                        comparison: Comparison::Eq,
                        bound: vec![value],
                        bitmap: false,
                    }),
                };
                return Ok(Some(probe));
            }
        }
        Ok(Some(sequential))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_custom_scan_needs_a_cheaper_uncapped_probe() {
        for (rows, hits, random_page_cost, indexed) in [
            (10., 1, 4., false),
            (10., 1, 1., true),
            (1000., 1, 4., true),
            (1000., 1, 25., false),
            (1000., PROBE_LIMIT, 4., false),
        ] {
            let mut plan = crate::OptimizedPlan {
                root: Operator::Scan {
                    table: 1,
                    access: ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Full)),
                },
                output: sql_types::RowLayout::new(vec![]),
                parameters: Default::default(),
                targets: vec![],
                origins: crate::physical_planner::ColumnOrigins::Relations(vec![]),
            };
            let predicate = Equality {
                column: 2,
                parameter: 0,
            };
            let cost = predicate
                .choose(&mut plan, |table, column, param, _| {
                    assert_eq!((*table, column, param), (1, 2, 0));
                    Ok::<_, ()>(Some(Estimate {
                        rows,
                        random_page_cost,
                        probe: Some((3, hits, ScalarValue::integer(7))),
                    }))
                })
                .unwrap()
                .unwrap();
            assert_eq!(
                matches!(
                    plan.root,
                    Operator::Scan {
                        access: ScanAccess::Secondary { index: 3, .. },
                        ..
                    }
                ),
                indexed
            );
            assert_eq!(cost < sequential_cost(rows), indexed);
        }
    }
}
