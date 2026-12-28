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

//! Estimate a parameterized equality scan on the authorized statement
//! snapshot. Compare the bounded probe with a full scan before binding.
use super::super::search::{Alternatives, Step};
use super::ScanStrategy;
use crate::path::{self, Cost};
use crate::{LogicalOperator, Statistics};
use query::{BoundParameter, ColumnRef, Comparison, Expr, Predicate};
use std::collections::BTreeSet;
use values::ScalarValue;

pub struct Equality {
    pub column: u64,
    pub parameter: usize,
}

impl Equality {
    fn capture(filters: &[Predicate]) -> Option<Self> {
        let [
            Predicate::Compare {
                left,
                right,
                operator,
                ..
            },
        ] = filters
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

// Model 128 narrow tuples per page plus per-row CPU and one equality test.
pub fn sequential_cost(rows: f64) -> f64 {
    (rows / 128.0).ceil() + rows * 0.0125
}

/// Stop reading once a frequent key can no longer justify a custom scan.
pub const PROBE_LIMIT: usize = 128;

pub struct Estimate {
    pub rows: f64,
    pub probe: Option<(sql_types::Oid, usize, ScalarValue)>,
}

impl Estimate {
    fn alternatives(self) -> Alternatives {
        // Once the bounded sample stops early, the true selectivity is
        // unknown. In that case we keep the full scan as the only path.
        let rows = self
            .probe
            .as_ref()
            .filter(|(_, hits, _)| *hits < PROBE_LIMIT)
            .map_or(self.rows, |(_, hits, _)| *hits as f64);
        let sequential = (
            Step::Scan(Box::new(ScanStrategy::primary(
                values::PrimaryKeySelection::Full,
            ))),
            Cost::Estimated {
                startup: 0.,
                total: path::Estimate {
                    rows,
                    cost: sequential_cost(self.rows),
                },
            },
        );
        let Some((index, _, value)) = self.probe.filter(|(_, hits, _)| *hits < PROBE_LIMIT) else {
            return Alternatives::One(sequential);
        };
        Alternatives::Pair {
            first: sequential,
            second: (
                Step::Scan(Box::new(ScanStrategy::index_only(index, value))),
                Cost::Estimated {
                    startup: 4.,
                    total: path::Estimate {
                        rows,
                        cost: 4.0 + rows * 0.025,
                    },
                },
            ),
            tolerance: 1.,
        }
    }
}

pub(super) fn select<C: Statistics>(
    catalog: &C,
    root: &LogicalOperator<'_>,
) -> Result<Option<Alternatives>, C::Error> {
    use LogicalOperator::*;
    let (input, columns) = match root {
        Project { input, columns, .. } => (input, columns),
        Aggregate {
            input,
            columns,
            keys,
            sets,
            having,
            ..
        } if keys.is_empty() && sets.is_empty() && having.is_empty() => (input, columns),
        _ => return Ok(None),
    };
    let Filter { input, predicates } = input.as_ref() else {
        return Ok(None);
    };
    let Some(key) = Equality::capture(predicates) else {
        return Ok(None);
    };
    let Scan {
        table, lock: None, ..
    } = input.as_ref()
    else {
        return Ok(None);
    };
    if table.sampling.is_some()
        || table.index_hints.is_some()
        || table.snapshot.is_some()
        || table.partitions.is_some()
    {
        return Ok(None);
    }

    // Preserve the logical column IDs. A system column such as xmin can
    // require a heap read even for an otherwise covering equality index.
    let mut columns_read = BTreeSet::from([key.column]);
    for item in columns {
        item.expression.read_columns(&mut columns_read);
    }
    let Some(estimate) = catalog.equality_sample(table, &key, &columns_read)? else {
        return Ok(None);
    };
    Ok(Some(estimate.alternatives()))
}
