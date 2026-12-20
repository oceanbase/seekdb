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
    if procedure::signature(oid).is_none() || procedure::ordered_set(oid).is_some()
        || matches!(oid, procedure::ARRAY_AGG | procedure::ARRAY_AGG_ARRAY)
        || procedure::json_aggregate(oid).is_some()
    {
        return None;
    }
    if agg.distinct && !matches!(oid, procedure::STRING_AGG | procedure::STRING_AGG_BYTEA) {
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

pub(super) fn choose(targets: &[&Expr], groups: &[&Expr]) -> Vec<SortKey> {
    let mut orders = Vec::new();
    for target in targets {
        let Expr::Aggregate(agg) = target else {
            continue;
        };
        if let Some(order) = request(agg, groups) {
            if !order.is_empty() {
                orders.push(order);
            }
        }
    }
    // A longer ordering satisfies all its prefixes. Keep the earliest
    // consumer when two incompatible orders serve the same number of calls.
    let mut best = None;
    let mut score = 0;
    for candidate in &orders {
        let count = orders
            .iter()
            .filter(|order| candidate.starts_with(order))
            .count();
        if count > score {
            best = Some(candidate);
            score = count;
        }
    }
    best.cloned().unwrap_or_default()
}
