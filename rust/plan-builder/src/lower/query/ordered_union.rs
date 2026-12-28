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
use super::{Input, PlanCatalog, ProjectionSpec};
use optimizer::Unsupported;
use physical_expr::InputSlot;
use physical_plan::{
    HeapFetch, IndexSearch, Inner, Operator as Node, PrimaryKeySelection, PrimaryScan, ScanAccess,
    SortKey, TupleSearch,
};
use std::sync::Arc;

pub(super) fn apply<C: PlanCatalog>(
    spec: &mut ProjectionSpec<'_>,
    child: &mut Input<C::Table, C::Index>,
    order: optimizer::physical_planner::order::Merge,
    catalog: &C,
) -> Result<(), C::Error> {
    let Inner::Query(plan) = &mut child.source else {
        return Err(Unsupported.into());
    };
    let Node::Append { children } = &plan.root else {
        return Err(Unsupported.into());
    };
    if children.len() != order.branches.len() || children.len() < 2 {
        return Err(Unsupported.into());
    }
    let key = SortKey {
        comparison: sql_types::query::SortComparison::Default,
        slot: InputSlot(order.slot),
        descending: false,
        nulls_first: false,
    };
    let layout = Arc::new(plan.output.clone());
    let mut arms = Vec::new();
    for (branch, paths) in children.iter().zip(order.branches) {
        let (scan, projection) = match branch {
            Node::Projection { input, expressions } => (&**input, Some(expressions)),
            node => (node, None),
        };
        let Some(table) = super::shape::full_scan(scan) else {
            return Err(Unsupported.into());
        };
        if paths.is_empty() {
            return Err(Unsupported.into());
        }
        let mut streams = Vec::new();
        for (position, index) in paths {
            let table = catalog.bind_leaf(table, position)?;
            let sorted = index.is_some();
            let access = if let Some(index) = index {
                let index = catalog.bind_index(&table, index)?;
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
            let mut stream = Node::Scan { table, access };
            if let Some(expressions) = projection {
                stream = Node::Projection {
                    input: Box::new(stream),
                    expressions: expressions.clone(),
                };
            }
            if !sorted {
                stream = Node::Sort {
                    input: Box::new(stream),
                    presorted: 0,
                    window_order: false,
                    keys: vec![key],
                    input_layout: layout.clone(),
                };
            }
            streams.push(stream);
        }
        arms.push(merge(streams, key, &layout));
    }
    plan.root = merge(arms, key, &layout);
    spec.input_order.push(0);
    Ok(())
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
        return nodes.pop().unwrap_or(Node::Append { children: nodes });
    }
    let right = nodes.split_off(nodes.len() / 2);
    Node::MergeAppend {
        children: Box::new([
            merge_keys(nodes, keys, layout),
            merge_keys(right, keys, layout),
        ]),
        keys: keys.to_vec(),
        input_layout: layout.clone(),
    }
}
