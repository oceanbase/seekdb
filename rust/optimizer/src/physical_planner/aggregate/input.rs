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

//! Group order supplied by an ordered derived relation or a merge join.
//! The chosen index identities and permutations survive slot assignment.
use super::{AggregateMethod, AggregateStrategy};
use crate::physical_planner::scan::OrderedIndex;
use crate::{LogicalOperator, Statistics, access};
use query::{ColumnRef, Expr, JoinKind, Predicate, RelationIndex, Var};
use sql_types::Oid;

pub struct GroupMerge {
    pub keys: Vec<(u64, u64)>,
    pub left: Option<OrderedIndex>,
    pub right: Option<OrderedIndex>,
    pub right_prefix: usize,
}

pub(crate) fn select<C: Statistics>(
    catalog: &mut C,
    node: &LogicalOperator<'_>,
    distinct: bool,
    strategy: &mut AggregateStrategy,
) -> Result<Option<GroupMerge>, C::Error> {
    use LogicalOperator::*;
    let Aggregate {
        input,
        keys,
        columns,
        sets,
        having,
        ..
    } = node
    else {
        return Ok(None);
    };
    if keys.is_empty() || !sets.is_empty() {
        return Ok(None);
    }
    let simple = if distinct || !having.is_empty() {
        None
    } else {
        simple_keys(columns, keys)
    };
    let input = match input.as_ref() {
        Filter { input, .. } if matches!(input.as_ref(), Inline { .. }) => input.as_ref(),
        input => input,
    };
    if let Inline {
        input,
        lateral: false,
        ..
    } = input
    {
        if let Some(groups) = simple {
            derived(input, &groups, &mut strategy.group_path);
        }
        return Ok(None);
    }
    let methods = catalog.join_methods();
    if strategy.method == AggregateMethod::Hash
        || !methods.merge
        || methods.hash
        || methods.nested_loop
    {
        return Ok(None);
    }
    let Join {
        left,
        right,
        kind: JoinKind::Inner,
        conditions,
        on_probes,
        lock: None,
        ..
    } = input
    else {
        return Ok(None);
    };
    let (
        Scan {
            table: left,
            relation: RelationIndex(0),
            lock: None,
            ..
        },
        Scan {
            table: right,
            relation: RelationIndex(1),
            lock: None,
            ..
        },
    ) = (left.as_ref(), right.as_ref())
    else {
        return Ok(None);
    };
    if conditions.is_empty() || !on_probes.is_empty() {
        return Ok(None);
    }
    let mut pairs = Vec::with_capacity(conditions.len());
    let mut terms = Vec::with_capacity(conditions.len());
    for predicate in conditions {
        let Some((var, right_id)) = access::join_equality(predicate, RelationIndex(1)) else {
            return Ok(None);
        };
        let Some(id) = var.catalog_id() else {
            return Ok(None);
        };
        let column_type = &var.column_type.sql_type;
        if var.relation.0 != 0
            || (!column_type.is_signed_integer() && column_type.builtin() != Some(Oid::TEXT))
        {
            return Ok(None);
        }
        let Predicate::Compare { left, right, .. } = predicate else {
            return Ok(None);
        };
        let lhs = Expr::Column(ColumnRef::Column(var));
        let rhs = if left == &lhs { right } else { left };
        pairs.push((id.0, right_id));
        terms.push((lhs, rhs.clone()));
    }
    let mut plan = GroupMerge {
        keys: pairs,
        left: None,
        right: None,
        right_prefix: 0,
    };
    if catalog.index_scans_enabled() {
        catalog.prepare_access(left, &[])?;
        catalog.prepare_access(right, &[])?;
        let columns = |source| {
            catalog.scan_metadata(source).map(|metadata| {
                metadata
                    .columns
                    .iter()
                    .map(|col| col.id)
                    .collect::<Vec<_>>()
            })
        };
        let left_keys = plan.keys.iter().map(|p| p.0).collect::<Vec<_>>();
        plan.left = catalog.ordered_access(left, &left_keys, &columns(left)?, false)?;
        if let Some(index) = &plan.left {
            let count = plan.keys.len();
            let permutation = super::group_sequence(
                count,
                index.positions.iter().copied().filter(|&i| i < count),
            );
            query::permutation::apply(permutation, |a, b| {
                plan.keys.swap(a, b);
                terms.swap(a, b);
            });
        }
        let right_keys = plan.keys.iter().map(|p| p.1).collect::<Vec<_>>();
        plan.right = catalog.ordered_access(right, &right_keys, &columns(right)?, false)?;
        // The replayable inner must supply the entire peer order.
        if plan
            .right
            .as_ref()
            .is_some_and(|index| index.positions.iter().copied().eq(0..plan.keys.len()))
        {
            plan.right_prefix = plan.keys.len();
        }
    }
    if let Some(groups) = simple {
        for (lhs, rhs) in terms {
            let mut matching = groups
                .iter()
                .enumerate()
                .filter(|(_, key)| **key == lhs || **key == rhs);
            let Some((_, key)) = matching.next() else {
                break;
            };
            strategy.group_path.push(key.clone());
            strategy.dependent_keys.extend(matching.map(|(i, _)| i));
        }
    }
    Ok(Some(plan))
}

fn column(e: &Expr) -> Option<&Var> {
    match e {
        Expr::Column(ColumnRef::Column(var)) => Some(var),
        _ => None,
    }
}

/// Return simple keys for which a change of comparison order preserves
/// both the partition and the semantics of each projected expression.
pub(crate) fn simple_keys(
    projection: &[query::TargetEntry<'_>],
    group_keys: &[query::SortKey],
) -> Option<Vec<Expr>> {
    if group_keys.len() < 2 || projection.iter().any(|t| t.expression.contains_window()) {
        return None;
    }
    group_keys
        .iter()
        .map(|k| {
            let e = match &k.expression {
                Expr::OutputRef { index, .. } => &projection.get(index.0)?.expression,
                e => e,
            };
            column(e).map(|_| e.clone())
        })
        .collect()
}

fn derived(input: &LogicalOperator<'_>, groups: &[Expr], path: &mut Vec<Expr>) {
    let LogicalOperator::Order { input, keys, .. } = input else {
        return;
    };
    let LogicalOperator::Project { columns, .. } = input.as_ref() else {
        return;
    };
    for key in keys {
        if key.descending || key.nulls_first || key.comparison != Default::default() {
            break;
        }
        let Some(slot) = crate::key_output(columns, &key.expression) else {
            break;
        };
        let Some(group) = groups.iter().find(|e| {
            column(e).is_some_and(|var| match var.identity {
                query::ColumnIdentity::Output(index) => index.0 == slot,
                _ => var.catalog_id().is_some_and(|id| id.0 == slot as u64 + 1),
            })
        }) else {
            break;
        };
        path.push(group.clone());
    }
}

// Resolve GROUP BY aliases before choosing a key permutation. These
// ordinals refer to the GROUP BY list, independently of input slots.
fn expression<'a>(
    columns: &'a [query::TargetEntry<'_>],
    key: &'a query::SortKey,
) -> Option<&'a Expr> {
    match &key.expression {
        Expr::OutputRef { index, .. } => columns.get(index.0).map(|target| &target.expression),
        expr => Some(expr),
    }
}

pub(super) fn hashable<C: Statistics>(
    catalog: &C,
    columns: &[query::TargetEntry<'_>],
    keys: &[query::SortKey],
    records: bool,
) -> bool {
    keys.iter().all(|key| {
        expression(columns, key)
            .and_then(Expr::sql_type)
            .is_some_and(|data_type| {
                catalog.hashable_group_column(&data_type) || records && data_type.is_composite()
            })
    })
}

pub(crate) fn output_prefix(
    node: &LogicalOperator<'_>,
    order: &[query::SortKey],
    dependent: &[usize],
) -> Vec<usize> {
    let LogicalOperator::Aggregate {
        keys,
        columns,
        sets,
        ..
    } = node
    else {
        return Vec::new();
    };
    if order.is_empty() || keys.is_empty() || !sets.is_empty() {
        return Vec::new();
    }
    order
        .iter()
        .map(|term| {
            let output = crate::key_output(columns, &term.expression)?;
            let expr = &columns.get(output)?.expression;
            let index = keys.iter().position(|key| {
                key.comparison == term.comparison && expression(columns, key) == Some(expr)
            })?;
            (!dependent.contains(&index)).then_some(index)
        })
        .collect::<Option<Vec<_>>>()
        .unwrap_or_default()
}

/// Consume the order delivered by the exact child selected for this
/// aggregate. No scan or join implementation needs to renumber a group.
pub(crate) fn extract(node: &mut LogicalOperator<'_>, strategy: &mut AggregateStrategy) {
    let LogicalOperator::Aggregate {
        keys,
        columns,
        input,
        ..
    } = node
    else {
        return;
    };
    if keys.is_empty() {
        return;
    }
    let child = match input.as_mut() {
        LogicalOperator::Filter { input, .. } => input.as_mut(),
        child => child,
    };
    if let LogicalOperator::Scan {
        strategy: Some(scan),
        ..
    } = child
    {
        strategy.group_path = std::mem::take(&mut scan.group_path);
        strategy.sequence = std::mem::take(&mut scan.group_sequence);
    }
    if strategy.sequence.is_empty() && !strategy.group_path.is_empty() {
        let preferred = strategy.group_path.iter().flat_map(|expr| {
            keys.iter()
                .enumerate()
                .filter_map(|(i, key)| (expression(columns, key) == Some(expr)).then_some(i))
        });
        strategy.sequence = super::group_sequence(keys.len(), preferred);
    }
}
