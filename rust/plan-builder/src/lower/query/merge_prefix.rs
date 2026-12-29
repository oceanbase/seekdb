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

//! Bind prefix projection and merging for an ordered UNION.
use query::{ColumnRef, Expr};

/// A DISTINCT parent may need only a prefix of each child's ordering.
/// Project away the unused suffix *after* local deduplication and merge the
/// sorted streams, leaving only adjacent duplicate removal to the parent.
pub(super) fn merge_ordered_prefix<T, I>(
    spec: &mut super::ProjectionSpec<'_>,
    child: &mut super::Input<T, I>,
) {
    use physical_plan::{Inner, Operator as Node, Projection};
    if !spec.distinct || spec.distinct_on > 0 || !spec.order.is_empty()
        || !spec.input_order.is_empty() || !spec.filter.is_empty()
        || !spec.group_keys.is_empty() || !spec.group_sets.is_empty() || !spec.having.is_empty()
        || spec.projection.is_empty() || !spec.projection.iter().enumerate().all(|(i,item)| {
            matches!(&item.expression, Expr::Column(ColumnRef::Column(var))
                if var.relation.0 == 0 && var.identity == query::ColumnIdentity::Output(query::OutputOrdinal(i)))
        })
    {
        return;
    }
    let Inner::Query(plan) = &mut child.source else {
        return;
    };
    let Node::Append { children } = &mut plan.root else {
        return;
    };
    let width = spec.projection.len();
    if width >= plan.output.len() || children.len() != 2 {
        return;
    }
    let mut order = None;
    for input in children.iter() {
        let Node::Distinct { input, .. } = input else {
            return;
        };
        let Node::Sort { keys, .. } = &**input else {
            return;
        };
        let Some(prefix) = keys.get(..width) else {
            return;
        };
        if !prefix
            .iter()
            .enumerate()
            .all(|(i, k)| k.slot.0 == i && !k.descending && !k.nulls_first)
        {
            return;
        }
        order = Some(prefix.to_vec());
    }
    let Some(keys) = order else { return };
    let project = |input| Node::Projection {
        input: Box::new(input),
        expressions: Projection::Prefix(width),
    };
    let [a, b] = std::mem::take(children)
        .try_into()
        .unwrap_or_else(|_| unreachable!("checked two streams"));
    plan.output = sql_types::RowLayout::new(plan.output.columns()[..width].to_vec());
    child.slots.truncate(width);
    plan.root = Node::MergeAppend {
        children: Box::new([project(a), project(b)]),
        input_layout: std::sync::Arc::new(plan.output.clone()),
        keys,
    };
    spec.input_order = (0..width).collect();
    spec.hash_distinct = false;
}
