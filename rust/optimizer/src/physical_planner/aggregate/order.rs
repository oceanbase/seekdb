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
fn request(agg: &Aggregate, groups: &[&Expr]) -> Option<Vec<SortKey>> {
    let oid = agg.function?.oid;
    if procedure::ordered_set(oid).is_some()
        || (agg.distinct && matches!(oid, procedure::ARRAY_AGG | procedure::ARRAY_AGG_ARRAY))
        || procedure::json_aggregate(oid).is_some()
    {
        return None;
    }
    if agg.distinct
        && procedure::signature(oid).is_some()
        && !matches!(oid, procedure::STRING_AGG | procedure::STRING_AGG_BYTEA)
        && !shared_distinct(agg)
    {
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

#[derive(Default)]
pub struct AggregateOrder {
    pub enabled: bool,
    pub keys: Vec<SortKey>,
    pub output_prefix: Vec<usize>,
    // Scalar projection, grouping and window expansion can duplicate or
    // deduplicate the same call. Match its logical signature in all layouts.
    consumers: Vec<Aggregate>,
}

impl AggregateOrder {
    pub fn presorted(&self, call: &Aggregate) -> bool {
        self.consumers.contains(call)
    }
}

pub(crate) fn select(
    node: &crate::LogicalOperator<'_>,
    order: &[SortKey],
    enabled: bool,
    dependent: &[usize],
) -> AggregateOrder {
    let mut plan = AggregateOrder {
        enabled,
        ..Default::default()
    };
    let crate::LogicalOperator::Aggregate {
        columns,
        keys,
        sets,
        having,
        ..
    } = node
    else {
        return plan;
    };
    if !enabled || !sets.is_empty() {
        return plan;
    }
    let groups: Vec<_> = keys
        .iter()
        .enumerate()
        .filter_map(|(i, key)| {
            if dependent.contains(&i) {
                return None;
            }
            match &key.expression {
                Expr::OutputRef { index, .. } => {
                    columns.get(index.0).map(|target| &target.expression)
                }
                expr => Some(expr),
            }
        })
        .collect();
    let mut orders = Vec::new();
    let mut collect = |expr: &Expr| {
        expr.visit_group_inputs(&[], &mut |input| {
            let Expr::Aggregate(call) = input else { return };
            if let Some(keys) = request(call, &groups) {
                orders.push((keys, call.as_ref().clone()));
            }
        });
    };
    for column in columns {
        collect(&column.expression);
    }
    for (i, key) in order.iter().enumerate() {
        if !columns
            .iter()
            .any(|column| column.expression == key.expression)
            && !order[..i]
                .iter()
                .any(|prior| prior.expression == key.expression)
        {
            collect(&key.expression);
        }
    }
    for predicate in having {
        predicate.for_each_child(&mut collect);
    }
    // A longer ordering satisfies all its prefixes. Keep the earliest
    // consumer when two incompatible orders serve the same number of calls.
    let mut best = None;
    let mut score = 0;
    for (candidate, call) in &orders {
        if candidate.is_empty() {
            continue;
        }
        let count = orders
            .iter()
            .filter(|(order, _)| !order.is_empty() && candidate.starts_with(order))
            .count();
        // A lone builtin retains its streaming count or local sorter.
        if shared_distinct(call) && count < 2 {
            continue;
        }
        if count > score {
            best = Some(candidate);
            score = count;
        }
    }
    plan.keys = best.cloned().unwrap_or_default();
    for (order, call) in orders {
        if plan.keys.starts_with(&order) && !plan.consumers.contains(&call) {
            plan.consumers.push(call);
        }
    }
    plan
}
