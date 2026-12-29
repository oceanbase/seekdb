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

//! Complete sorted DISTINCT keys before considering ordered inputs.

use crate::LogicalOperator;
use query::{Expr, SortKey};

pub(crate) fn complete_order(root: &mut LogicalOperator<'_>) {
    use LogicalOperator::*;
    let mut implicit = Vec::new();
    let (distinct, order) = match root {
        Order { input, keys, .. } => (input.as_mut(), keys),
        Distinct { .. } => (&mut *root, &mut implicit),
        _ => return,
    };
    let Distinct {
        input,
        prefix,
        requested_order,
        ..
    } = distinct
    else {
        return;
    };
    if *prefix != 0 {
        return;
    }
    let (columns, source) = match input.as_ref() {
        Project { columns, input, .. }
        | Window { columns, input, .. }
        | Aggregate { columns, input, .. } => (columns, input),
        _ => return,
    };
    if !matches!(source.as_ref(), Scan { .. } | Inline { .. })
        || !columns
            .iter()
            .all(|item| matches!(item.expression, Expr::Column(_)))
    {
        return;
    }
    *requested_order = order.len();
    for (position, item) in columns.iter().enumerate() {
        if !order.iter().any(|key| {
            crate::key_output(columns, &key.expression)
                .is_some_and(|slot| slot == position || columns[slot].expression == item.expression)
        }) {
            order.push(SortKey {
                comparison: Default::default(),
                expression: item.expression.clone(),
                descending: false,
                nulls_first: false,
            });
        }
    }
    *prefix = order.len();
    if !implicit.is_empty() {
        let input = Box::new(std::mem::replace(root, Values { cells: Vec::new() }));
        *root = Order {
            strategy: None,
            input,
            keys: implicit,
        };
    }
}

use query::{ColumnRef, Comparison, JoinKind, Predicate};

#[derive(Default)]
pub struct DistinctStrategy {
    pub input_order: Vec<usize>,
    pub hash: bool,
    pub hash_record: Option<bool>,
    pub fixed: Option<usize>,
}

pub(super) fn select<C: crate::Statistics>(
    catalog: &C,
    input: &mut LogicalOperator<'_>,
    prefix: usize,
    order: &[SortKey],
    unordered: bool,
) -> Result<DistinctStrategy, C::Error> {
    use LogicalOperator::*;
    let mut strategy = DistinctStrategy {
        hash: unordered && catalog.hash_aggregation_enabled(),
        ..Default::default()
    };
    if prefix != 0 {
        ordered_subquery(input, prefix, order, &mut strategy.input_order);
    }
    let input = &*input;
    if prefix != 0 || !order.is_empty() || !catalog.hash_aggregation_enabled() {
        return Ok(strategy);
    }
    let columns = match input {
        Project { columns, .. } | Window { columns, .. } | Aggregate { columns, .. } => columns,
        _ => return Err(crate::Unsupported.into()),
    };
    strategy.hash |= !catalog.sort_enabled();
    if strategy.hash {
        strategy.hash_record = Some(hashable_records(
            catalog,
            columns
                .iter()
                .filter_map(|item| item.expression.sql_type())
                .filter(|column| column.is_composite())
                .map(|column| column.oid()),
        )?);
    }
    if let Project { input, .. } = input {
        strategy.fixed = fixed_output(columns, input);
        strategy.hash |= strategy.fixed.is_some();
    }
    Ok(strategy)
}
// A fixed key is still available as a dependent output of the group.
// Keep at least one varying key so empty input never produces a row.
fn fixed_output(
    projection: &[query::TargetEntry<'_>],
    input: &LogicalOperator<'_>,
) -> Option<usize> {
    let LogicalOperator::Filter { input, predicates } = input else {
        return None;
    };
    let node = input.as_ref();
    let [
        Predicate::Compare {
            left,
            operator,
            right: Expr::SignedInteger { .. },
            ..
        },
    ] = predicates.as_slice()
    else {
        return None;
    };
    let Expr::Column(ColumnRef::Column(v)) = left else {
        return None;
    };
    if !matches!(node,LogicalOperator::Join{kind:JoinKind::Inner,..}) || v.relation.0!=0
        || crate::access::key_comparison(*operator)!=Some(Comparison::Eq)
        || !projection.iter().all(|t|matches!(&t.expression,Expr::Column(ColumnRef::Column(c)) if c.column_type.sql_type.is_signed_integer()))
        || projection.iter().all(|t|&t.expression==left){return None;}
    projection.iter().position(|t| &t.expression == left)
}

// Catalog-dependent eligibility belongs here, before expression binding loses
// access to the declared fields of a named composite.
fn hashable_records<C: crate::Statistics>(
    catalog: &C,
    types: impl Iterator<Item = sql_types::Oid>,
) -> Result<bool, C::Error> {
    let mut found = false;
    for oid in types {
        if !catalog.hashable_record(oid)? {
            return Ok(false);
        }
        found = true;
    }
    Ok(found)
}

/// Map a subquery's leading order to DISTINCT ON positions. A tie breaker
/// cannot be moved in front of any remaining group key.
fn ordered_subquery(
    input: &mut LogicalOperator<'_>,
    distinct_on: usize,
    requested: &[SortKey],
    input_order: &mut Vec<usize>,
) {
    let LogicalOperator::Project {
        input: node,
        columns: projection,
        ..
    } = input
    else {
        return;
    };
    let LogicalOperator::Inline {
        input,
        lateral: false,
        ..
    } = node.as_mut()
    else {
        return;
    };
    let LogicalOperator::Order { input, keys, .. } = input.as_mut() else {
        return;
    };
    let LogicalOperator::Project {
        columns,
        final_outputs,
        ..
    } = input.as_mut()
    else {
        return;
    };
    let slot = |expr: &Expr| {
        let Expr::Column(ColumnRef::Column(var)) = expr else {
            return None;
        };
        match var.identity {
            query::ColumnIdentity::Output(index) => Some(index.0),
            _ => usize::try_from(var.catalog_id()?.0).ok()?.checked_sub(1),
        }
    };
    let Some(projected) = projection
        .iter()
        .map(|item| slot(&item.expression))
        .collect::<Option<Vec<_>>>()
    else {
        return;
    };
    let Some(order) = requested
        .iter()
        .map(|key| match &key.expression {
            Expr::OutputRef { index, .. } => projected.get(index.0).copied(),
            expr => slot(expr),
        })
        .collect::<Option<Vec<_>>>()
    else {
        return;
    };
    let Some(inner) = keys
        .iter()
        .map(|key| crate::key_output(columns, &key.expression))
        .collect::<Option<Vec<_>>>()
    else {
        return;
    };
    if distinct_on > order.len() {
        return;
    }
    for (key, &slot) in keys.iter().zip(&inner) {
        let Some(i) = order[..distinct_on].iter().position(|&n| n == slot) else {
            break;
        };
        let outer = &requested[i];
        if outer.comparison != key.comparison
            || outer.descending != key.descending
            || outer.nulls_first != key.nulls_first
            || input_order.contains(&i)
        {
            break;
        }
        input_order.push(i);
    }
    // A simple projection can discard an unused suffix without renumbering
    // Vars. Retain every column required by either ordering.
    if !input_order.is_empty()
        && columns
            .iter()
            .all(|c| matches!(c.expression, Expr::Column(_)))
    {
        if let Some(&last) = projected.iter().chain(&order).chain(&inner).max() {
            columns.truncate(last + 1);
            final_outputs.retain(|&i| i <= last);
        }
    }
}
