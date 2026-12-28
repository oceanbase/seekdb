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

//! Cost independent, bounded integer series under ordered DISTINCT. Local
//! filters run at their own scans and the smaller product can be reused.
use super::super::{hash::local_filter, smaller_left};
use super::Requirements;
use crate::{LogicalOperator, Statistics, physical_planner::subquery::series_size};
use query::{ColumnRef, Expr, JoinKind, Predicate};

fn cardinality(node: &LogicalOperator<'_>) -> Option<u64> {
    let LogicalOperator::FunctionScan {
        argument,
        ordinality: false,
        probes,
        ..
    } = node
    else {
        return None;
    };
    if !probes.is_empty() {
        return None;
    }
    series_size(argument)
}

fn eligible(mut node: &LogicalOperator<'_>, spec: &Requirements<'_>) -> bool {
    if !spec.distinct
        || spec.order.is_empty()
        || !spec.group_keys.is_empty()
        || !spec.group_sets.is_empty()
        || !spec.having.is_empty()
        || spec.projection.iter().any(|t| {
            t.expression
                .exceeds_volatility(sql_types::postgres::routines::Volatility::Immutable)
                || t.expression.contains_aggregate()
                || t.expression.contains_window()
        })
    {
        return false;
    }
    let mut size = 1u64;
    let mut width = 1;
    while let LogicalOperator::Join {
        left,
        right,
        kind: JoinKind::Inner,
        conditions,
        on_probes,
        lock: None,
        ..
    } = node
    {
        if !conditions.is_empty() || !on_probes.is_empty() {
            return false;
        }
        let Some(rows) = cardinality(right) else {
            return false;
        };
        size = size.saturating_mul(rows.max(1));
        width += 1;
        node = left;
    }
    // Inner query plans are buffered. Bound their worst case independently
    // of predicate estimates, which are used only to pick the join order.
    width > 1
        && cardinality(node).is_some_and(|rows| size.saturating_mul(rows.max(1)) <= 4096)
        && spec
            .filter
            .iter()
            .all(|p| local_filter(p).is_some_and(|pos| pos < width))
}

/// Read factors in estimated cardinality order. A materialized prefix
/// becomes the inner input, so each step records which side to replay.
#[derive(Clone)]
pub struct Product {
    pub first: usize,
    pub steps: Vec<Factor>,
    pub hash_distinct: bool,
}
#[derive(Clone)]
pub struct Factor {
    pub relation: usize,
    pub replay_prefix: bool,
}

pub(super) fn select<C: Statistics>(
    mut node: &LogicalOperator<'_>,
    spec: &Requirements<'_>,
    catalog: &C,
) -> Option<Product> {
    if !eligible(node, spec) {
        return None;
    }
    let mut scans = Vec::new();
    while let LogicalOperator::Join { left, right, .. } = node {
        scans.push(right.as_ref());
        node = left;
    }
    scans.push(node);
    let mut inputs = Vec::with_capacity(scans.len());
    for (pos, scan) in scans.into_iter().rev().enumerate() {
        let mut rows = cardinality(scan)? as f64;
        for _ in spec.filter.iter().filter(|p| local_filter(p) == Some(pos)) {
            rows = (rows / 3.).max(1.);
        }
        inputs.push((rows, pos));
    }
    // A factor absent from the key only repeats existing values. Without
    // estimated fan-out, one sort followed by Unique is cheaper.
    fn uses(expr: &Expr, pos: usize) -> bool {
        matches!(expr, Expr::Column(ColumnRef::Column(v)) if v.relation.0 == pos)
            || expr.any_child(|child| uses(child, pos))
    }
    let hash_distinct = catalog.hash_aggregation_enabled()
        && inputs.iter().any(|(rows, pos)| {
            *rows > 1.0 && !spec.projection.iter().any(|t| uses(&t.expression, *pos))
        });
    inputs.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut iter = inputs.into_iter();

    let (mut estimate, first) = iter.next()?;
    let mut steps = Vec::new();
    for (rows, relation) in iter {
        steps.push(Factor {
            relation,
            replay_prefix: !steps.is_empty() && estimate > 1.,
        });
        estimate *= rows;
    }
    Some(Product {
        first,
        steps,
        hash_distinct,
    })
}

pub(in crate::physical_planner::join) fn prefer_left_buffer<C: Statistics>(
    node: &LogicalOperator<'_>,
    filters: &[Predicate],
    catalog: &C,
) -> Result<bool, C::Error> {
    let LogicalOperator::Join {
        left,
        right,
        kind: JoinKind::Inner,
        conditions,
        on_probes,
        lock: None,
        ..
    } = node
    else {
        return Ok(false);
    };
    let (
        LogicalOperator::Scan {
            table: a,
            lock: None,
            ..
        },
        LogicalOperator::Scan {
            table: b,
            lock: None,
            ..
        },
    ) = (&**left, &**right)
    else {
        return Ok(false);
    };
    if a.only != b.only
        || !conditions.is_empty()
        || !on_probes.is_empty()
        || [a, b].iter().any(|t| {
            t.sampling.is_some()
                || t.snapshot.is_some()
                || t.partitions.is_some()
                || t.index_hints.is_some()
        })
    {
        return Ok(false);
    }
    if filters.is_empty() {
        return smaller_left(a, b, catalog);
    }
    if a.id != b.id || a.version != b.version {
        return Ok(false);
    }
    // Two scans of the same materialized row set already share its storage.
    // Put its restricted scan on the outside to minimize inner rescans.
    // For heap scans, buffering the restricted side saves materialization.
    let side = usize::from(a.id == catalog_types::Oid::INVALID);
    fn local(expr: &Expr, side: usize, found: &mut bool) -> bool {
        match expr {
            Expr::Column(ColumnRef::Column(v)) => {
                *found = true;
                v.relation.0 == side
            }
            Expr::Column(_) | Expr::Subquery { .. } | Expr::OutputRef { .. } => false,
            _ => !expr.any_child(|child| !local(child, side, found)),
        }
    }
    let mut found = false;
    Ok(filters
        .iter()
        .all(|p| p.is_immutable() && !p.any_child(|expr| !local(expr, side, &mut found)))
        && found)
}

/// Reusing an entire derived result does not imply its own inner scan
/// repeats. A singleton first input drives one pass over its partner.
pub(in crate::physical_planner::join) fn single_pass<C: Statistics>(
    node: &LogicalOperator<'_>,
    catalog: &C,
) -> Result<bool, C::Error> {
    let LogicalOperator::Inline {
        input,
        lateral: false,
        ..
    } = node
    else {
        return Ok(false);
    };
    let LogicalOperator::Project { input, .. } = &**input else {
        return Ok(false);
    };
    let LogicalOperator::Join {
        left,
        kind: JoinKind::Inner,
        conditions,
        ..
    } = &**input
    else {
        return Ok(false);
    };
    let LogicalOperator::Scan { table, .. } = &**left else {
        return Ok(false);
    };
    Ok(conditions.is_empty() && catalog.estimated_rows(table)?.is_some_and(|n| n <= 1.))
}
