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

//! A limited window may need just its first peer group. Cost the probe,
//! including lookahead, against a complete pass with an inner sort.
use crate::physical_planner::scan::choose::Demand;
use crate::{LogicalOperator, Statistics, access};
use query::{ColumnRef, Expr, JoinKind, Predicate, RelationIndex};
use sql_types::{Oid, query::FrameBound};

#[derive(Clone, Copy)]
pub enum Method {
    Probe { index: Oid, position: usize },
    Merge { index: Oid },
    Hash,
}

pub struct WindowJoin {
    pub left: u64,
    pub right: u64,
    pub source: Oid,
    pub strategy: Method,
}
impl WindowJoin {
    pub fn ordered(&self) -> bool {
        !matches!(self.strategy, Method::Hash)
    }
}

fn column(expr: &Expr) -> Option<&query::Var> {
    match expr {
        Expr::Column(ColumnRef::Column(v)) => Some(v),
        _ => None,
    }
}

fn right_filter(predicate: &Predicate) -> bool {
    let Predicate::Compare { left, right, .. } = predicate else {
        return false;
    };
    let local = |expr: &Expr| {
        column(expr).is_some_and(|v| v.relation.0 == 1)
            || matches!(expr, Expr::SignedInteger { .. } | Expr::Literal(_))
    };
    local(left) && local(right) && predicate.is_immutable()
}

pub(crate) fn select<C: Statistics>(
    catalog: &mut C,
    window: &LogicalOperator<'_>,
    demand: Demand<'_>,
) -> Result<Option<WindowJoin>, C::Error> {
    let LogicalOperator::Window { input, columns, .. } = window else {
        return Ok(None);
    };
    let (node, filters) = match input.as_ref() {
        LogicalOperator::Filter { input, predicates } => (input.as_ref(), predicates.as_slice()),
        input => (input, &[][..]),
    };
    let limit = demand.limit;
    let Some(count) = limit.count else {
        return Ok(None);
    };
    if !catalog.index_scans_enabled()
        || !demand.order.is_empty()
        || demand.distinct.is_some()
        || !filters.iter().all(right_filter)
    {
        return Ok(None);
    }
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
        return Ok(None);
    };
    let (
        LogicalOperator::Scan {
            table: l,
            lock: None,
            ..
        },
        LogicalOperator::Scan {
            table: r,
            lock: None,
            ..
        },
    ) = (&**left, &**right)
    else {
        return Ok(None);
    };
    if !on_probes.is_empty()
        || [l, r]
            .iter()
            .any(|t| t.sampling.is_some() || t.index_hints.is_some() || t.snapshot.is_some())
    {
        return Ok(None);
    }
    let [
        condition @ Predicate::Compare {
            left: a, right: b, ..
        },
    ] = conditions.as_slice()
    else {
        return Ok(None);
    };
    let Some((lhs, right)) = access::join_equality(condition, RelationIndex(1)) else {
        return Ok(None);
    };
    let Some(id) = lhs.catalog_id() else {
        return Ok(None);
    };
    if !lhs.column_type.sql_type.is_signed_integer() {
        return Ok(None);
    }
    let left = id.0;
    let right_key = if column(a).is_some_and(|v| v.relation.0 == 1) {
        a
    } else {
        b
    };
    let covered = |expr: &Expr| {
        column(expr).is_some_and(|v| {
            v.catalog_id().is_some_and(|id| {
                (v.relation.0 == 0 && id.0 == left) || (v.relation.0 == 1 && id.0 == right)
            })
        })
    };
    let mut order = None;
    let mut blocking = false;
    for item in columns {
        let Expr::Window(w) = &item.expression else {
            if covered(&item.expression) {
                continue;
            }
            return Ok(None);
        };
        if w.filter.is_some()
            || !w.arguments.iter().all(covered)
            || !w.specification.partition.is_empty()
            || w.frame_offsets
                .iter()
                .flatten()
                .any(|o| o.value.depends_on_row())
        {
            return Ok(None);
        }
        let ordered = match &w.specification.order[..] {
            [] => false,
            [k] if !k.descending && !k.nulls_first && column(&k.expression) == Some(&lhs) => true,
            _ => return Ok(None),
        };
        if order.replace(ordered).is_some_and(|prev| prev != ordered) {
            return Ok(None);
        }
        // The framed executor buffers complete partitions. The default
        // running aggregate needs only one peer group and one lookahead.
        blocking |= w.frame_written
            || matches!(
                w.frame.end,
                FrameBound::Following | FrameBound::UnboundedFollowing
            )
            || w.alias.is_some()
            || !sql_types::postgres::builtins::procedure::signature(w.function.oid)
                .is_some_and(|p| p.kind == sql_types::postgres::routines::ProcedureKind::Aggregate);
    }
    let Some(ordered) = order else {
        return Ok(None);
    };
    let methods = catalog.join_methods();
    // A probe on a non-leading member inspects a complete inner index.
    // Compare the probes needed through the last peer plus lookahead
    // with one pass over each input and a sort on the inner side.
    let rows = catalog.estimated_rows(l)?.unwrap_or(1000.).max(1.);
    let inner = catalog.estimated_rows(r)?.unwrap_or(1000.).max(1.);
    let groups = catalog
        .estimated_groups(l, left)?
        .unwrap_or(rows)
        .clamp(1., rows);
    let probes = (count.saturating_add(limit.offset) as f32 + rows / groups).min(rows);
    let merge = rows + inner + inner * inner.log2();

    let probe = !blocking && methods.nested_loop && probes * inner < merge;
    if !ordered && !methods.hash || ordered && (!filters.is_empty() || !probe && !methods.merge) {
        return Ok(None);
    }
    catalog.prepare_access(l, &[])?;
    let Some(path) = catalog.ordered_access(l, &[left], &[left], true)? else {
        return Ok(None);
    };
    if path.fetch_heap || path.positions != [0] {
        return Ok(None);
    }
    let strategy = if ordered {
        catalog.prepare_access(r, &[])?;
        let Some((index, position)) = catalog.parameter_access(r, right_key)? else {
            return Ok(None);
        };
        if position == 0 || catalog.ordered_access(r, &[], &[right], true)?.is_none() {
            return Ok(None);
        }
        if probe {
            Method::Probe { index, position }
        } else {
            Method::Merge { index }
        }
    } else {
        Method::Hash
    };
    Ok(Some(WindowJoin {
        left,
        right,
        source: path.index,
        strategy,
    }))
}
