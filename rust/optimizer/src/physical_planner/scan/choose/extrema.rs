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

//! An endpoint can stand in for MIN or MAX only when its key, NULL
//! semantics and the complete residual predicate are accounted for.

use super::super::Extremum;
use super::{Demand, Requirements, ScanBinding, Statistics, access};
use query::{ColumnRef, Comparison, Expr, Predicate};
use sql_types::postgres::builtins::procedure;
use values::IndexEndpoint;

pub(crate) fn direction<C: Statistics>(
    catalog: &C,
    target: &Expr,
) -> Result<Option<bool>, C::Error> {
    let Expr::Aggregate(aggregate) = target else {
        return Ok(None);
    };
    let Some(function) = aggregate.function else {
        return Ok(None);
    };
    if procedure::signature(function.oid).is_none() {
        return Ok(None);
    }
    let definition = catalog.aggregate(function)?;
    if !definition.transition_strict
        || definition.initial_value.is_some()
        || definition.final_function != sql_types::Oid::INVALID
    {
        return Ok(None);
    }
    Ok(procedure::extremum(definition.transition))
}

pub(super) fn select<C: Statistics>(
    catalog: &C,
    source: &ScanBinding<'_>,
    spec: &Requirements<'_, '_>,
    demand: Demand<'_>,
) -> Result<Option<Extremum>, C::Error> {
    if demand.parallel
        || source.index_hints.is_some()
        || source.sampling.is_some()
        || source.snapshot.is_some()
        || demand.limit.count.is_some()
        || demand.limit.offset != 0
        || !spec.group_keys.is_empty()
        || !spec.group_sets.is_empty()
        || !spec.having.is_empty()
        || spec.distinct_on != 0
        || spec.lock
    {
        return Ok(None);
    }
    let Some(first) = spec.projection.first() else {
        return Ok(None);
    };
    let Some(reverse) = direction(catalog, &first.expression)? else {
        return Ok(None);
    };
    if let Some(value) = constant(spec, catalog.evaluator()) {
        return Ok(Some(Extremum::Constant(value)));
    }
    if !catalog.index_scans_enabled() {
        return Ok(None);
    }
    // Merging leaf endpoints produces one scalar per visible extremum.
    // A hidden aggregate or a computation over it still needs the full
    // aggregate input. Only direct target references can be rebound.
    if spec.filter.is_empty() && demand.requested_order == 0
        && spec.order.iter().all(|key| {
            matches!(key.expression, Expr::OutputRef { .. })
                || spec.projection.iter().any(|item| item.expression == key.expression)
        })
    {
        let mut merge = Vec::new();
        for item in spec.projection {
            let Some(id) = target_key(&item.expression) else {
                break;
            };
            if item.sql_type.is_none() {
                break;
            }
            let Some(descending) = direction(catalog, &item.expression)? else {
                break;
            };
            let leaves = catalog.endpoint_indexes(source, id)?;
            if leaves.len() < 2 {
                break;
            }
            merge.push((descending, leaves));
        }
        if merge.len() == spec.projection.len() {
            return Ok(Some(Extremum::Merge(merge)));
        }
    }
    let Some((keys, bounds)) = bounds(spec, reverse) else {
        return Ok(None);
    };
    let Some(path) = catalog.ordered_access(source, &keys, &keys, true)? else {
        return Ok(None);
    };
    if path.fetch_heap || !path.positions.iter().copied().eq(0..keys.len()) {
        return Ok(None);
    }
    Ok(Some(Extremum::Endpoint {
        index: path.index,
        bounds,
        hash: catalog.hash_aggregation_enabled(),
    }))
}

fn extremum(spec: &Requirements<'_, '_>, reverse: bool) -> Option<(u64, bool)> {
    if !spec.group_keys.is_empty()
        || !spec.group_sets.is_empty()
        || !spec.having.is_empty()
        || spec.lock
        || spec.distinct_on != 0
    {
        return None;
    }
    let [target, rest @ ..] = spec.projection else {
        return None;
    };
    fn independent(e: &Expr, agg: &Expr) -> bool {
        if e == agg {
            return true;
        }
        !matches!(
            e,
            Expr::Column(_)
                | Expr::Aggregate(_)
                | Expr::Window(_)
                | Expr::Subquery { .. }
                | Expr::Quantified { .. }
        ) && !e.any_child(|v| !independent(v, agg))
    }
    if !spec
        .order
        .iter()
        .all(|key| independent(&key.expression, &target.expression))
        || !rest
            .iter()
            .all(|item| independent(&item.expression, &target.expression))
    {
        return None;
    }
    Some((target_key(&target.expression)?, reverse))
}

pub(crate) fn target_key(expr: &Expr) -> Option<u64> {
    let Expr::Aggregate(agg) = expr else {
        return None;
    };
    if agg.filter.is_some() || !agg.order.is_empty() {
        return None;
    }
    let [Expr::Column(ColumnRef::Column(var))] = agg.arguments.as_slice() else {
        return None;
    };
    if !var.column_type.sql_type.is_signed_integer() {
        return None;
    }
    Some(var.catalog_id()?.0)
}
fn bounds(spec: &Requirements<'_, '_>, reverse: bool) -> Option<(Vec<u64>, IndexEndpoint<Expr>)> {
    let (id, reverse) = extremum(spec, reverse)?;
    let mut keys = vec![];
    let mut endpoint = IndexEndpoint {
        lower: i64::MIN,
        upper: i64::MAX,
        prefix: vec![],
        parameter: None,
        reverse,
        descending: false,
        nulls_first: false,
    };
    for p in spec.filter {
        let Predicate::Compare {
            operator,
            left: Expr::Column(ColumnRef::Column(field)),
            right: Expr::SignedInteger { value, .. },
            ..
        } = p
        else {
            return None;
        };
        if !field.column_type.sql_type.is_signed_integer() {
            return None;
        }
        let column = field.catalog_id()?.0;
        let op = access::key_comparison(*operator)?;
        if column != id {
            if op != Comparison::Eq || keys.contains(&column) {
                return None;
            }
            keys.push(column);
            endpoint.prefix.push(*value);
        } else if !endpoint.restrict(op, *value) {
            return None;
        }
    }
    keys.push(id);
    Some((keys, endpoint))
}

/// For a constant argument, a single qualifying row establishes the result.
/// A known NULL fails the IS NOT NULL test before the scan is opened.
fn constant(
    spec: &Requirements<'_, '_>,
    evaluator: &dyn crate::ExpressionEvaluator,
) -> Option<values::ScalarValue> {
    let [item] = spec.projection else {
        return None;
    };
    if !spec.group_keys.is_empty()
        || !spec.group_sets.is_empty()
        || !spec.having.is_empty()
        || spec.lock
        || !spec.order.is_empty()
        || spec.distinct
        || !spec.filter.is_empty()
    {
        return None;
    }
    let Expr::Aggregate(agg) = &item.expression else {
        return None;
    };
    let [arg] = &agg.arguments[..] else {
        return None;
    };
    if agg.filter.is_some()
        || !agg.order.is_empty()
        || !arg.is_immutable()
        || arg.depends_on_row()
        || arg.uses_parameter()
        || arg.contains_set_returning_call()
    {
        return None;
    }
    evaluator.try_evaluate_aggregate_argument(arg)
}
