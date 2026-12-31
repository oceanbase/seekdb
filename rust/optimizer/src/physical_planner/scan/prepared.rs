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

use physical_plan::OperatorKind;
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
        let [predicate] = q.filter.as_slice() else {
            return None;
        };
        Self::from_predicate(predicate)
    }

    fn from_predicate(predicate: &Predicate) -> Option<Self> {
        let Predicate::Compare {
            left,
            right,
            operator,
            ..
        } = predicate
        else {
            return None;
        };
        if crate::access::key_comparison(*operator) != Some(Comparison::Eq)
            || !left.sql_type()?.is_signed_integer()
            || left.sql_type() != right.sql_type()
        {
            return None;
        }
        let (var, value) = match (left, right) {
            (Expr::Column(ColumnRef::Column(var)), value)
            | (value, Expr::Column(ColumnRef::Column(var))) => (var, value),
            _ => return None,
        };
        let Expr::Parameter(
            BoundParameter::Prepare { index, .. } | BoundParameter::Value { index, .. },
        ) = value
        else {
            return None;
        };
        Some(Self {
            column: var.catalog_id()?.0,
            parameter: *index,
        })
    }
}

/// A parameter has no known frequency at plan time. Estimate an average
/// non-null key, without sampling or storing a value from the first EXECUTE.
pub(crate) fn parameter_prefix<C: crate::physical_planner::PlanCatalog>(
    catalog: &C,
    table: &C::Table,
    source: &query::RelationRef<'_>,
    primary_key: Option<u64>,
    filter: &[Predicate],
) -> Result<Option<(C::Index, IndexSearch)>, C::Error> {
    use crate::physical_planner::cost::{heap_pages, CPU_OPERATOR_COST, CPU_TUPLE_COST};
    let [predicate] = filter else { return Ok(None) };
    let Some(Equality { column, parameter }) = Equality::from_predicate(predicate) else {
        return Ok(None);
    };
    // Keep compact primary point probes ahead of a redundant secondary.
    if primary_key == Some(column) { return Ok(None); }
    let Some((index, allow_bitmap)) = catalog.parameter_prefix(table, column)? else {
        return Ok(None);
    };
    let allow_index = catalog.index_scans_enabled();
    if !allow_index && !allow_bitmap {
        return Ok(None);
    }
    let rows = f64::from(catalog.estimated_rows(source)?.unwrap_or(1000.)).max(1.);
    // With no table statistics a guessed fanout can make a bitmap look
    // cheap even for a tiny heap. Retain the original path unless forced.
    let groups = catalog.estimated_join_keys(source, column)?;
    if groups.is_none() && catalog.seqscan_enabled() && catalog.analyzed_rows(source)?.is_none() {
        return Ok(None);
    }
    let distinct = f64::from(groups.unwrap_or(200.)).max(1.);
    let nonnull = f64::from(catalog.nonnull_fraction(source, column)?.unwrap_or(1.));
    let hits = (rows * nonnull / distinct).max(1.);
    let pages = heap_pages(rows, catalog.estimated_payload(source)?);
    let random = catalog.random_page_cost();
    let cpu = CPU_TUPLE_COST + CPU_OPERATOR_COST;
    let sequential = pages + rows * cpu;
    // Both paths descend once. A bitmap pays to collect locators, but
    // visits each heap page only once, in physical order.
    let index_cost = random + hits * CPU_OPERATOR_COST;
    let lookup = index_cost + hits * cpu;
    let direct = lookup + hits * random;
    let touched = (2. * pages * hits / (2. * pages + hits)).ceil().min(pages);
    let per_page = if touched < 2. { random } else {
        random - (random - 1.) * (touched / pages).sqrt()
    };
    let bitmap = lookup + hits * CPU_OPERATOR_COST + touched * per_page;
    let use_bitmap = allow_bitmap && (!allow_index || bitmap < direct);
    let cost = if use_bitmap { bitmap } else { direct };
    if catalog.seqscan_enabled() && sequential <= cost {
        return Ok(None);
    }
    Ok(Some((index, IndexSearch::ParameterPrefix {
        parameter,
        bitmap: use_bitmap,
        rows: hits,
        index_cost,
        cost,
    })))
}

fn simple_scan<T, I>(
    node: &mut Operator<T, I>,
    aggregate: bool,
) -> Option<(&T, &mut ScanAccess<I>)> {
    match node {
        Operator { kind: OperatorKind::Aggregate { input, keys, .. }, .. } if keys.is_empty() && !aggregate => {
            simple_scan(input, true)
        }
        Operator { kind: OperatorKind::Projection { input, .. }, .. } | Operator { kind: OperatorKind::Filter { input, .. }, .. } => {
            simple_scan(input, aggregate)
        }
        Operator { kind: OperatorKind::Scan {
            table,
            access: path @ (ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Full))
                | ScanAccess::Secondary { key: IndexSearch::ParameterPrefix { .. }, .. }),
        }, .. } => Some((table, path)),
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
    pub allow_sequential: bool,
    pub probe: Option<(I, usize, ScalarValue)>,
}

impl Equality {
    /// The callback may decline when cache policy prefers a generic plan
    /// or the relation cannot be sampled on the statement snapshot.
    pub fn choose<T, I, E>(
        self,
        plan: &mut crate::OptimizedPlan<'_, T, I>,
        estimate: impl FnOnce(&T, u64, usize, Option<&[usize]>, Option<f64>) -> Result<Option<Estimate<I>>, E>,
    ) -> Result<Option<f64>, E> {
        let slots = plan.root.scan_slots();
        let Some((table, path)) = simple_scan(&mut plan.root, false) else {
            return Ok(None);
        };
        // A prefix scan already has a value-independent cost. Let the
        // session record it and apply the same generic-plan policy.
        let prefix_cost = match path {
            ScanAccess::Secondary { key: IndexSearch::ParameterPrefix { cost, .. }, .. } => Some(*cost),
            _ => None,
        };
        let Some(sample) = estimate(table, self.column, self.parameter, slots.as_deref(), prefix_cost)? else {
            return Ok(None);
        };
        let sequential = sequential_cost(sample.rows);
        if let Some((index, hits, value)) = sample.probe {
            let probe = sample.random_page_cost + hits as f64 * 0.025;
            if hits < PROBE_LIMIT && probe < prefix_cost.unwrap_or(sequential).min(sequential) {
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
            // A capped sample can reveal a hot key despite a low average.
            if prefix_cost.is_some() && sample.allow_sequential && hits == PROBE_LIMIT {
                *path = ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Full));
                return Ok(Some(sequential));
            }
        }
        Ok(Some(prefix_cost.unwrap_or(sequential)))
    }
}
