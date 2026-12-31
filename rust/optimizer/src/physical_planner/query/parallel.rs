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

//! Choose worker-local DISTINCT and aggregate paths over a shared snapshot.
use physical_plan::OperatorKind;
mod collections;
pub(super) use collections::rewrite as collections;
use super::{AccessStrategy, ParallelScan, PlanCatalog, ProjectionSpec};
use physical_plan::{AggregateExpr, GroupingSet, IndexSearch, Operator as Node, PrimaryKeySelection};
use query::{Expr, Predicate};

/// A complete sort of forwarded columns can run separately over each
/// range. Range Gather Merge compares ascending signed keys with NULLS LAST.
pub(super) fn ordered_scan<C: PlanCatalog>(
    root: &mut Node<C::Table, C::Index>,
    catalog: &C,
) -> Result<(), C::Error> {
    let Node { kind: OperatorKind::Sort { input, input_layout, keys, presorted: 0, window_order: false }, .. } = root
        else { return Ok(()) };
    if keys.is_empty() || catalog.locks_rows() || !catalog.sort_enabled()
        || keys.iter().any(|key| key.descending || key.nulls_first
            || key.comparison != sql_types::query::SortComparison::Default
            || !input_layout.column(key.slot.0).is_some_and(|column| column.sql_type.is_signed_integer()))
    {
        return Ok(());
    }
    let Some((table, _)) = input.forwarded_scan() else { return Ok(()) };
    let Some(scan) = catalog.parallel_scan(table, false, false, 1)? else { return Ok(()) };
    let keys = keys.clone();
    *root = Node::draft(OperatorKind::Gather {
        mode: physical_plan::GatherMode::Ranges,
        input: Box::new(std::mem::replace(root, Node::draft(OperatorKind::OneRow))),
        splits: scan.splits,
        leader_end: None,
        keys,
    });
    Ok(())
}

pub(super) struct Gather {
    scan: ParallelScan,
    hash: bool,
    index_order: Vec<usize>,
}

fn simple(expr: &Expr) -> bool {
    matches!(expr, Expr::Column(_) | Expr::SignedInteger { .. } | Expr::UnsignedInteger { .. })
        && expr.sql_type().is_some_and(|ty| ty.is_signed_integer())
}

pub(super) fn choose<C: PlanCatalog>(
    catalog: &C, table: &C::Table, spec: &ProjectionSpec<'_>, access: &mut AccessStrategy<C::Index>,
    first: bool,
) -> Result<Option<Gather>, C::Error> {
    if spec.lock.is_some() || !spec.group_keys.is_empty() || !spec.group_sets.is_empty()
        || !spec.having.is_empty() || spec.hash_distinct || !spec.final_outputs.is_empty()
    {
        return Ok(None);
    }
    let index = !spec.input_order.is_empty() && spec.input_order.len() == spec.projection.len()
        && spec.requested_order == 0;
    if spec.distinct {
        if !spec.filter.is_empty() || (!index && (!spec.order.is_empty() || spec.distinct_on > 0)) {
            return Ok(None);
        }
    } else if !first || spec.filter.is_empty() || !spec.order.is_empty()
        || !spec.filter.iter().all(|p| matches!(p,
            Predicate::Compare { left, right, operator, .. }
                if operator.operation().is_some() && simple(left) && simple(right)))
    {
        return Ok(None);
    }
    let Some(scan) = catalog.parallel_scan(table, index, !spec.distinct, 1)? else { return Ok(None) };
    let mut computed = false;
    for item in &spec.projection {
        let expr = &item.expression;
        if simple(expr) { continue; }
        let Expr::Call { sql: Some(function), operands, .. } = expr else { return Ok(None) };
        // Workers have no session services. Only a standalone, non-reporting
        // scalar body may execute there, even with an explicit SAFE marking.
        if !spec.distinct || !catalog.parallel_safe(function.oid)?
            || !operands.iter().all(simple) || !function.inline(operands).is_some_and(|e| simple(&e))
        {
            return Ok(None);
        }
        computed = true;
    }
    match access {
        AccessStrategy::Base(PrimaryKeySelection::Full) if !index => (),
        AccessStrategy::Index { value: IndexSearch::Tuple(key), .. }
            if key.heap.is_none() && !key.bitmap && key.bound.is_empty() => {
                if computed && !index { *access = AccessStrategy::Base(PrimaryKeySelection::Full); }
                else if !index { return Ok(None); }
            }
        _ => return Ok(None),
    }
    Ok(Some(Gather {
        scan, hash: catalog.hash_aggregation_enabled() && !computed && !index,
        index_order: spec.input_order.clone(),
    }))
}

impl Gather {
    pub(super) fn apply<T, I>(self, root: &mut Node<T, I>) {
        let splits = self.scan.splits;
        let node = match root {
            Node { kind: OperatorKind::Limit { input, .. }, .. } if matches!(**input, Node { kind: OperatorKind::Distinct { .. }, .. }) => &mut **input,
            node => node,
        };
        match node {
            Node { kind: OperatorKind::Limit { input, count: 1, offset: 0 }, .. } => {
                let local = Node::draft(OperatorKind::Limit {
                    input: std::mem::replace(input, Box::new(Node::draft(OperatorKind::OneRow))), count: 1, offset: 0,
                });
                **input = Node::draft(OperatorKind::Gather { mode: physical_plan::GatherMode::Ranges, input: Box::new(local), leader_end: None, splits, keys: Vec::new() });
            }
            Node { kind: OperatorKind::Distinct { input, input_layout, keys }, .. } => {
                if keys.len() != input_layout.len() || keys.iter().any(|key| key.descending || key.nulls_first)
                    || !input_layout.columns().iter().all(|c| c.sql_type.is_signed_integer())
                {
                    return;
                }
                let merge = if self.index_order.is_empty() {
                    let Node { kind: OperatorKind::Sort { keys: order, .. }, .. } = &**input else { return };
                    order.clone()
                } else {
                    if self.index_order.len() != keys.len() { return; }
                    self.index_order.iter().map(|&i| keys[i]).collect()
                };
                if self.hash {
                    let Node { kind: OperatorKind::Sort { input: source, .. }, .. } = &mut **input else { return };
                    let expressions = (0..keys.len()).map(|i| AggregateExpr::GroupKey(physical_expr::InputSlot(i))).collect();
                    let group = Node::draft(OperatorKind::Aggregate {
                        hashed: false,
                        input: std::mem::replace(source, Box::new(Node::draft(OperatorKind::OneRow))),
                        input_layout: input_layout.clone(), keys: keys.clone(),
                        sets: vec![GroupingSet { key_count: keys.len(), order: keys.clone() }], expressions,
                    });
                    **source = group;
                }
                let mut local = std::mem::replace(input, Box::new(Node::draft(OperatorKind::OneRow)));
                if !self.hash {
                    local = Box::new(Node::draft(OperatorKind::Distinct {
                        input: local, input_layout: input_layout.clone(), keys: keys.clone(),
                    }));
                }
                **input = Node::draft(OperatorKind::Gather { mode: physical_plan::GatherMode::Ranges, input: local, leader_end: None, splits, keys: merge });
            }
            _ => (),
        }
    }
}
