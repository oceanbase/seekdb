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

//! Choose a shared order only for calls whose inputs can safely be
//! evaluated before grouping. Each unmatched call sorts its own tuples.
use query::{Aggregate, Expr, Function, SortKey};
use sql_types::postgres::builtins::procedure;

fn plain_input(expr: &Expr) -> Option<&Expr> {
    match expr {
        Expr::Column(_) => Some(expr),
        Expr::Call {
            function: Function::CatalogCast { cast, context },
            operands,
            ..
        } if *context == sql_types::postgres::routines::Coercion::Implicit
            && cast.method == sql_types::postgres::routines::CastMethod::Binary =>
        {
            plain_input(operands.first()?)
        }
        _ => None,
    }
}

/// A group key is constant within a group, even when the aggregate asks
/// for the opposite direction. Constants do not participate in pathkeys.
pub(super) fn request(agg: &Aggregate, groups: &[&Expr]) -> Option<Vec<SortKey>> {
    let oid = agg.function?.oid;
    if procedure::ordered_set(oid).is_some()
        || (agg.distinct && matches!(oid, procedure::ARRAY_AGG | procedure::ARRAY_AGG_ARRAY))
        || (procedure::json_aggregate(oid).is_some() && (groups.is_empty() || agg.distinct || agg.filter.is_some()))
    {
        return None;
    }
    if agg.distinct && procedure::signature(oid).is_some()
        && !matches!(oid, procedure::STRING_AGG | procedure::STRING_AGG_BYTEA)
        && !shared_distinct(agg) {
        return None;
    }
    if !agg.distinct && agg.order.is_empty() {
        return None;
    }
    let mut order = agg.order.clone();
    if agg.distinct {
        for arg in &agg.arguments {
            if !order.iter().any(|key| key.expression == *arg) {
                order.push(SortKey {
                    expression: arg.clone(),
                    comparison: Default::default(),
                    descending: false,
                    nulls_first: false,
                });
            }
        }
    }
    let mut keys = Vec::new();
    for mut key in order {
        if key.expression.is_volatile() {
            return None;
        }
        if matches!(
            key.expression,
            Expr::Literal(_)
                | Expr::Boolean(_)
                | Expr::SignedInteger { .. }
                | Expr::UnsignedInteger { .. }
                | Expr::Null
        ) {
            continue;
        }
        if let Some(input) = plain_input(&key.expression) {
            key.expression = input.clone();
        } else if agg.filter.is_some() {
            // FILTER can suppress an error raised while evaluating the key.
            return None;
        }
        if !groups.contains(&&key.expression) && !keys.contains(&key) {
            keys.push(key);
        }
    }
    Some(keys)
}

fn shared_distinct(agg: &Aggregate) -> bool {
    agg.distinct
        && agg.filter.is_none()
        && agg.order.is_empty()
        && matches!(agg.arguments.as_slice(), [Expr::Column(_)])
        && agg.function.is_some_and(|p| {
            matches!(
                p.oid,
                procedure::COUNT_ANY
                    | procedure::SUM_INT2
                    | procedure::SUM_INT4
                    | procedure::SUM_INT8
            )
        })
}

pub(super) fn choose(targets: &[&Expr], groups: &[&Expr]) -> Vec<SortKey> {
    let mut orders = Vec::new();
    for target in targets {
        let Expr::Aggregate(agg) = target else {
            continue;
        };
        if let Some(order) = request(agg, groups) {
            if !order.is_empty() {
                orders.push((order,shared_distinct(agg)));
            }
        }
    }
    // A longer ordering satisfies all its prefixes. Keep the earliest
    // consumer when two incompatible orders serve the same number of calls.
    let mut best = None;
    let mut score = 0;
    for (candidate,shared) in &orders {
        let count = orders
            .iter()
            .filter(|(order,_)| candidate.starts_with(order))
            .count();
        // A lone builtin retains its streaming count or local sorter.
        if *shared && count < 2 {continue}
        if count > score {
            best = Some(candidate);
            score = count;
        }
    }
    best.cloned().unwrap_or_default()
}

/// Choose a grouping order whose leading comparison keys satisfy the
/// requested result order. Output slots and input slots need not coincide.
pub(super) fn group_prefix(
    groups: &[executor::plan::SortKey],
    required: &[executor::plan::SortKey],
    outputs: &[executor::plan::AggregateExpr],
) -> Option<Vec<executor::plan::SortKey>> {
    let mut order = Vec::with_capacity(groups.len());
    for key in required {
        let executor::plan::AggregateExpr::GroupKey(slot) = outputs.get(key.slot.0)? else {
            return None;
        };
        if !groups.iter().any(|g| g.slot == *slot && g.comparison == key.comparison) {
            return None;
        }
        if !order.iter().any(|g: &executor::plan::SortKey| g.slot == *slot) {
            order.push(executor::plan::SortKey { slot: *slot, ..*key });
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
// sort. Bind the requested keys to that sort's input before lowering
// discards the correspondence between expressions and slots.
pub(super) fn input_order(
    agg: &Aggregate,
    expr: &executor::plan::AggregateExpr,
    shared: &[SortKey],
    group_order: &[executor::plan::SortKey],
    inputs: &[&Expr],
) -> Option<Vec<executor::plan::SortKey>> {
    use executor::plan::{AggregateExpr, SortKey as PhysicalSortKey};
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
                            .map(scalar::InputSlot)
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
