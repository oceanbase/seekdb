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

//! Merge ordered UNION ALL scans under a simple derived table. Local
//! projections run against the parent layout, including for reordered leaves.
use physical_plan::OperatorKind;
use super::{Input, LogicalPlan, PlanCatalog, ProjectionSpec};
use physical_plan::{
    HeapFetch, IndexSearch, Inner, Operator as Node, PrimaryKeySelection, PrimaryScan,
    ScanAccess, SortKey, TupleSearch,
};
use query::{ColumnIdentity, ColumnRef, Expr, SetBranchExecution};
use physical_expr::InputSlot;
use sql_types::query::SetOperator;
use std::sync::Arc;

pub(super) struct Order {
    slot: usize,
    expressions: Vec<Expr>,
}

pub(super) fn request(spec: &ProjectionSpec<'_>, node: &LogicalPlan<'_>) -> Option<Order> {
    let [key] = spec.order.as_slice() else {
        return None;
    };
    if key.descending
        || key.nulls_first
        || spec.distinct
        || !spec.group_keys.is_empty()
        || !spec.group_sets.is_empty()
        || !spec.having.is_empty()
        || !spec.filter.is_empty()
        || !spec.input_order.is_empty()
        || spec
            .projection
            .iter()
            .any(|t| t.expression.contains_set_returning_call())
    {
        return None;
    }
    let expr = match &key.expression {
        Expr::OutputRef { index, .. } => &spec.projection.get(index.0)?.expression,
        other => other,
    };
    let Expr::Column(ColumnRef::Column(var)) = expr else {
        return None;
    };
    let ColumnIdentity::Output(index) = var.identity else {
        return None;
    };
    let LogicalPlan::Inline {
        input,
        lateral: false,
        ..
    } = node
    else {
        return None;
    };
    let LogicalPlan::Project { input, .. } = &**input else {
        return None;
    };
    let LogicalPlan::Set {
        values: false,
        operator: SetOperator::UnionAll,
        branches,
    } = &**input
    else {
        return None;
    };
    let mut expressions = Vec::new();
    for (branch, state) in branches {
        if *state != SetBranchExecution::Read {
            return None;
        }
        let LogicalPlan::Project { input, columns, .. } = branch else {
            return None;
        };
        let LogicalPlan::Scan {
            table, lock: None, ..
        } = &**input
        else {
            return None;
        };
        if table.sampling.is_some()
            || table.index_hints.is_some()
            || table.snapshot.is_some()
            || columns
                .iter()
                .any(|c| !c.expression.is_immutable() || c.expression.contains_set_returning_call())
        {
            return None;
        }
        expressions.push(columns.get(index.0)?.expression.clone());
    }
    Some(Order {
        slot: index.0,
        expressions,
    })
}

pub(super) fn apply<C: PlanCatalog>(
    spec: &mut ProjectionSpec<'_>,
    child: &mut Input<C::Table, C::Index>,
    order: Order,
    catalog: &C,
) -> Result<(), C::Error> {
    let Inner::Query(plan) = &mut child.source else {
        return Ok(());
    };
    let Node { kind: OperatorKind::Append { children }, .. } = &plan.root else {
        return Ok(());
    };
    if children.len() != order.expressions.len() || children.len() < 2 {
        return Ok(());
    }
    let key = SortKey {
        comparison: sql_types::query::SortComparison::Default,
        slot: InputSlot(order.slot),
        descending: false,
        nulls_first: false,
    };
    let layout = Arc::new(plan.output.clone());
    let mut indexed = 0;
    let mut leaves = 0;
    let mut arms = Vec::new();
    for (branch, expr) in children.iter().zip(&order.expressions) {
        let (scan, projection) = match branch {
            Node { kind: OperatorKind::Projection { input, expressions }, .. } => (&**input, Some(expressions)),
            node => (node, None),
        };
        let Some(table) = super::shape::full_scan(scan) else {
            return Ok(());
        };
        let paths = catalog.ordered_leaves(table, expr)?;
        if paths.is_empty() {
            return Ok(());
        }
        let mut streams = Vec::new();
        for (table, index) in paths {
            let sorted = index.is_some();
            leaves += 1;
            let access = if let Some(index) = index {
                indexed += 1;
                ScanAccess::Secondary {
                    index,
                    key: IndexSearch::Tuple(TupleSearch {
                        heap: Some(HeapFetch::Ordered),
                        comparison: query::Comparison::Eq,
                        bound: Vec::new(),
                        bitmap: false,
                    }),
                }
            } else {
                ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Full))
            };
            let mut stream = Node::draft(OperatorKind::Scan { table, access });
            if let Some(expressions) = projection {
                stream = Node::draft(OperatorKind::Projection {
                    input: Box::new(stream),
                    expressions: expressions.clone(),
                });
            }
            if !sorted {
                stream = Node::draft(OperatorKind::Sort {
                    input: Box::new(stream),
                    presorted: 0, window_order: false,
                    keys: vec![key],
                    input_layout: layout.clone(),
                });
            }
            streams.push(stream);
        }
        arms.push(merge(streams, key, &layout));
    }
    // Avoid scattering a full sort into mostly unsorted input streams.
    if indexed == 0 || (catalog.sort_enabled() && indexed * 2 < leaves) {
        return Ok(());
    }
    plan.root = merge(arms, key, &layout);
    spec.input_order.push(0);
    Ok(())
}

/// A leaf index uses the parent column identifiers, while the consumer
/// compares projected slots. Sort the missing suffix in the projected
/// layout and merge the streams without assuming disjoint range bounds.
pub(super) fn partitions<C: PlanCatalog>(
    root: &mut Node<C::Table, C::Index>,
    catalog: &C,
) -> Result<(), C::Error> {
    use physical_plan::{Projection, ProjectionItem};
    let root = match root {
        Node { kind: OperatorKind::Limit { input, .. }, .. } => input.as_mut(),
        node => node,
    };
    let Node { kind: OperatorKind::Sort { input, keys, input_layout, presorted: 0, window_order: false }, .. } = root
        else { return Ok(()) };
    let Node { kind: OperatorKind::Projection { input, expressions }, .. } = input.as_ref() else { return Ok(()) };
    let Node { kind: OperatorKind::Scan {
        table,
        access: ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Full)),
    }, .. } = input.as_ref() else { return Ok(()) };
    let mut required = Vec::new();
    for slot in 0..input_layout.len() {
        let source = match expressions {
            Projection::Prefix(_) => slot,
            Projection::Expressions { items, .. } => {
                let Some(ProjectionItem::Forward(source)) = items.get(slot) else { return Ok(()) };
                source.0
            }
        };
        let Some(id) = catalog.stored_column(table, source)? else { return Ok(()) };
        required.push(id);
    }
    let order = keys.iter().take_while(|key| {
        !key.descending && !key.nulls_first && key.comparison == Default::default()
    }).map(|key| required[key.slot.0]).collect::<Vec<_>>();
    if order.is_empty() || keys.iter().any(|key| key.comparison != Default::default()) {
        return Ok(());
    }
    let paths = catalog.ordered_partitions(table, &order, &required)?;
    if paths.is_empty() { return Ok(()) }
    let mut streams = Vec::new();
    for (table, index) in paths {
        let prefix = index.positions.iter().zip(0..order.len()).take_while(|(a,b)| **a == *b).count();
        let mut stream = Node::draft(OperatorKind::Projection {
            input: Box::new(Node::draft(OperatorKind::Scan { table, access: super::merge_group::scan(index) })),
            expressions: expressions.clone(),
        });
        if prefix < keys.len() {
            stream = Node::draft(OperatorKind::Sort {
                input: Box::new(stream),
                input_layout: input_layout.clone(),
                keys: keys.clone(),
                presorted: if catalog.incremental_sort_enabled() { prefix } else { 0 },
                window_order: false,
            });
        }
        streams.push(stream);
    }
    *root = merge_keys(streams, keys, input_layout);
    Ok(())
}

/// Each arm is a plain scan with an order requested by the parent. If none
/// can provide even a prefix, keep the single sort above Append so a LIMIT
/// can still use a bounded heap.
pub(super) fn combine<T, I>(
    children: Vec<Node<T, I>>,
    keys: &[SortKey],
    output: &[sql_types::ColumnDesc],
) -> Node<T, I> {
    if children.iter().all(|child| matches!(child, Node { kind: OperatorKind::Sort { presorted: 0, .. }, .. })) {
        let children = children.into_iter().map(|child| {
            let Node { kind: OperatorKind::Sort { input, .. }, .. } = child else { unreachable!() };
            *input
        }).collect();
        Node::draft(OperatorKind::Append { children })
    } else {
        let layout = Arc::new(sql_types::RowLayout::new(output.to_vec()));
        merge_keys(children, keys, &layout)
    }
}

// Balance the binary pull operators to keep their stack depth logarithmic.
pub(super) fn merge<T, I>(
    nodes: Vec<Node<T, I>>,
    key: SortKey,
    layout: &Arc<sql_types::RowLayout>,
) -> Node<T, I> {
    merge_keys(nodes, &[key], layout)
}

pub(super) fn merge_keys<T, I>(
    mut nodes: Vec<Node<T, I>>,
    keys: &[SortKey],
    layout: &Arc<sql_types::RowLayout>,
) -> Node<T, I> {
    // Pruning may leave no streams. An empty Append is already ordered
    // and terminates immediately without constructing a merge cursor.
    if nodes.len() < 2 {
        return nodes.pop().unwrap_or(Node::draft(OperatorKind::Append { children: nodes }));
    }
    let right = nodes.split_off(nodes.len() / 2);
    Node::draft(OperatorKind::MergeAppend {
        children: Box::new([merge_keys(nodes, keys, layout), merge_keys(right, keys, layout)]),
        keys: keys.to_vec(),
        input_layout: layout.clone(),
    })
}
