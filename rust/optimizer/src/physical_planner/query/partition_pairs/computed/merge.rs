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

//! Merge paths for aligned expression partitions. Build explicit input
//! sorts so the key ordering is available to subsequent merge joins.
use physical_plan::OperatorKind;
use super::*;
use physical_plan::SortKey;

pub(in super::super) fn fields(
    slots: &[u64],
    columns: &[catalog_types::Column],
) -> Option<Vec<ColumnDesc>> {
    slots
        .iter()
        .map(|id| Some(columns.iter().find(|c| c.id == *id)?.column_type.clone()))
        .collect()
}

pub(in super::super) fn sort<T, I>(
    node: Node<T, I>,
    columns: &[ColumnDesc],
    slot: InputSlot,
) -> Node<T, I> {
    Node::draft(OperatorKind::Sort {
        input: Box::new(node),
        input_layout: Arc::new(RowLayout::new(columns.to_vec())),
        keys: vec![SortKey {
            slot,
            descending: false,
            nulls_first: false,
            comparison: Default::default(),
        }],
        presorted: 0,
        window_order: false,
    })
}

pub(in super::super) fn join<T, I>(
    outer: Node<T, I>,
    inner: Node<T, I>,
    columns: &[ColumnDesc],
    keys: (InputSlot, InputSlot),
    output: JoinOutput,
) -> Node<T, I> {
    Node::draft(OperatorKind::Join {
        outer: Box::new(outer),
        inner: Inner::Query(Box::new(PhysicalPlan {
            root: inner,
            output: RowLayout::new(columns.to_vec()),
        })),
        method: JoinMethod::Merge { keys: vec![keys] },
        condition: JoinCondition {
            reuse: InnerReuse::Scan,
            on_probes: vec![],
            parent_width: 0,
            lateral: false,
            left_nulls: None,
            output,
            predicates: Default::default(),
        },
    })
}

// (A LEFT B) RIGHT C can start with C LEFT A. Only the surviving A
// keys can match B, so the second merge needs an explicit re-sort.
pub(super) fn preserved<T, I>(
    tables: [T; 3],
    columns: [&[ColumnDesc]; 3],
    keys: [InputSlot; 3],
    expr: &Arc<PhysicalExpr>,
    tests: &[Arc<PhysicalExpr>],
) -> Node<T, I> {
    let [a, b, c] = tables;
    let [l, m, r] = columns;
    let [i, j, k] = keys;
    let first = sort(keyed(c, k.0, expr, tests), r, k);
    let next = sort(outer_node(Inner::Table(a)), l, i);
    let local = join(
        first,
        next,
        l,
        (k, i),
        JoinOutput::PreserveLeft {
            null_width: l.len(),
        },
    );
    let mut fields = r.to_vec();
    fields.extend_from_slice(l);
    let pivot = InputSlot(r.len() + i.0);
    let left = sort(local, &fields, pivot);
    let right = sort(outer_node(Inner::Table(b)), m, j);
    let result = join(
        left,
        right,
        m,
        (pivot, j),
        JoinOutput::PreserveLeft {
            null_width: m.len(),
        },
    );
    let items = (r.len()..fields.len() + m.len())
        .chain(0..k.0)
        .map(|s| Item::Forward(InputSlot(s)))
        .collect();
    Node::draft(OperatorKind::Projection {
        input: Box::new(result),
        expressions: Projection::from_items(items, 0),
    })
}
