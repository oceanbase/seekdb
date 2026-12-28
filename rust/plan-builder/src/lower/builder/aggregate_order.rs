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

//! Bind selected aggregate orders to grouping and input slots.
use query::{Aggregate, Expr, SortKey};

/// Choose a grouping order whose leading comparison keys satisfy the
/// requested result order. Output slots and input slots need not coincide.
pub(super) fn group_prefix(
    groups: &[physical_plan::SortKey],
    required: &[physical_plan::SortKey],
    outputs: &[physical_plan::AggregateExpr],
) -> Option<Vec<physical_plan::SortKey>> {
    let mut order = Vec::with_capacity(groups.len());
    for key in required {
        let physical_plan::AggregateExpr::GroupKey(slot) = outputs.get(key.slot.0)? else {
            return None;
        };
        if !groups.iter().any(|g| g.slot == *slot && g.comparison == key.comparison) {
            return None;
        }
        if !order.iter().any(|g: &physical_plan::SortKey| g.slot == *slot) {
            order.push(physical_plan::SortKey { slot: *slot, ..*key });
        }
    }
    for group in groups {
        if !order.iter().any(|g| g.slot == group.slot) {
            order.push(*group);
        }
    }
    Some(order)
}

// An order may have moved out of the transition into the shared group
// sort. Bind the requested keys to that sort's input before projection
// discards the correspondence between expressions and slots.
pub(super) fn input_order(
    agg: &Aggregate,
    expr: &physical_plan::AggregateExpr,
    shared: &[SortKey],
    group_order: &[physical_plan::SortKey],
    inputs: &[&Expr],
) -> Option<Vec<physical_plan::SortKey>> {
    use physical_plan::{AggregateExpr, SortKey as PhysicalSortKey};
    let local = match expr {
        AggregateExpr::OrderedSet(call) => &call.order[..],
        AggregateExpr::Ordered { keys, .. } => keys,
        AggregateExpr::User { order, .. } | AggregateExpr::ArrayAgg { order, .. } => order,
        _ => &[],
    };
    if !local.is_empty() {
        Some(local.get(..agg.order.len())?.to_vec())
    } else {
        agg.order
            .iter()
            .map(|key| {
                let slot = shared
                    .iter()
                    .position(|k| k == key)
                    .and_then(|i| group_order.get(group_order.len() - shared.len() + i))
                    .map(|key| key.slot)
                    .or_else(|| {
                        inputs
                            .iter()
                            .position(|e| **e == key.expression)
                            .map(physical_expr::InputSlot)
                    })?;
                Some(PhysicalSortKey {
                    slot,
                    comparison: key.comparison,
                    descending: key.descending,
                    nulls_first: key.nulls_first,
                })
            })
            .collect()
    }
}
