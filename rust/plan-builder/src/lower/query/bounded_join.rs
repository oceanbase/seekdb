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

//! Install the selected loop orientation while preserving the SQL output order.
use super::{lateral_join, outer_node};
use physical_plan::{
    Inner, InnerReuse, JoinMethod, Operator as Node, Projection, ProjectionItem,
};

// Swap a single-pass loop without changing the logical range slots.
// Cardinality estimates influence cost only; every matching pair survives.
pub(super) fn drive_right<T, I>(
    root: Node<T, I>,
    left_width: usize,
    right_width: usize,
) -> Node<T, I> {
    let Node::Join {
        outer,
        inner,
        method: JoinMethod::NestedLoop { probe: None },
        mut condition,
    } = root
    else {
        return root;
    };
    let map = |slot: usize| {
        Some(if slot < left_width {
            right_width + slot
        } else {
            slot - left_width
        })
    };
    let predicates: Option<Vec<_>> = condition
        .predicates
        .iter()
        .map(|p| lateral_join::remap(p, &map))
        .collect();
    let (Some(predicates), Some(_)) = (predicates, super::shape::full_scan(&outer)) else {
        return Node::Join {
            outer,
            inner,
            method: JoinMethod::NestedLoop { probe: None },
            condition,
        };
    };
    let Node::Scan { table, .. } = *outer else {
        unreachable!()
    };
    condition.reuse = InnerReuse::Scan;
    condition.predicates = physical_expr::ExpressionGroup::predicates(predicates);
    let input = Node::Join {
        outer: Box::new(outer_node(inner)),
        inner: Inner::Table(table),
        condition,
        method: JoinMethod::NestedLoop { probe: None },
    };
    let items = (right_width..right_width + left_width)
        .chain(0..right_width)
        .map(|s| ProjectionItem::Forward(physical_expr::InputSlot(s)))
        .collect();
    Node::Projection {
        input: Box::new(input),
        expressions: Projection::from_items(items, 0),
    }
}
