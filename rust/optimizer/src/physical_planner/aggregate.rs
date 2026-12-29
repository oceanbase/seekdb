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

//! Grouping strategies use logical keys and the requested output order.
//! Dependent keys are ordinals in the GROUP BY list, independent of layout.

pub(crate) mod input;
pub mod partition;
pub mod collections;
pub use input::GroupMerge;
pub(crate) mod order;
pub use order::AggregateOrder;

use crate::{LogicalOperator, ScalarProbe, Statistics};
use query::{ColumnRef, Comparison, Expr, JoinKind, Predicate, SortKey, TargetEntry, Var};

#[derive(Default)]
pub struct AggregateStrategy {
    pub parallel:Option<Box<collections::Parallel>>,
    pub partition:Option<Box<partition::Grouping>>,
    pub scalar:Option<Box<partition::Scalar>>,
    pub windows:super::window::WindowStrategy,
    pub order: AggregateOrder,
    pub group_path: Vec<Expr>,
    pub sequence: Vec<usize>,
    pub method: AggregateMethod,
    pub dependent_keys: Vec<usize>,
    pub hash_record: bool,
    pub fixed_group: bool,
}

#[derive(Default, PartialEq, Eq)]
pub enum AggregateMethod {
    #[default]
    Plain,
    Sorted,
    Hash,
}

struct Grouping<'a, 'sql> {
    projection: &'a [TargetEntry<'sql>],
    group_keys: &'a [SortKey],
    group_sets: &'a [Vec<usize>],
    having: &'a [Predicate],
    order: &'a [SortKey],
    group_parameters: bool,
}

fn needs_order(expr: &Expr) -> bool {
    match expr {
        Expr::Aggregate(aggregate) => aggregate.distinct || !aggregate.order.is_empty(),
        _ => expr.any_child(needs_order),
    }
}

impl Grouping<'_, '_> {
    fn can_hash_group_inputs(&self) -> bool {
        !self
            .projection
            .iter()
            .any(|item| needs_order(&item.expression))
            && !self
                .having
                .iter()
                .any(|predicate| predicate.any_child(needs_order))
    }

    fn groups_expanded_rows(&self) -> bool {
        self.group_keys.iter().any(|key| {
            let expression = match &key.expression {
                Expr::OutputRef { index, .. } => self
                    .projection
                    .get(index.0)
                    .map_or(&key.expression, |target| &target.expression),
                value => value,
            };
            expression.contains_set_returning_call()
        })
    }
}

pub(super) fn select<C: Statistics>(
    catalog: &C,
    plan: &LogicalOperator<'_>,
    order: &[SortKey],
) -> Result<AggregateStrategy, C::Error> {
    let LogicalOperator::Aggregate {
        input,
        columns,
        keys,
        sets,
        having,
        ..
    } = plan
    else {
        return Err(crate::Unsupported.into());
    };
    if keys.is_empty() && sets.is_empty() {
        return Ok(AggregateStrategy::default());
    }
    let node = input.as_ref();
    let group_parameters = matches!(node, LogicalOperator::ScalarApply { probes, .. }
        if probes.iter().any(|(_, probe)| matches!(probe, ScalarProbe::Rows(row) if !row.independent)));
    let spec = Grouping {
        projection: columns,
        group_keys: keys,
        group_sets: sets,
        having,
        order,
        group_parameters,
    };
    let mut strategy = AggregateStrategy {
        method: AggregateMethod::Sorted,
        ..Default::default()
    };
    let mut hash_group = catalog.hash_aggregation_enabled()
        && (matches!(node, LogicalOperator::Join { .. }) && (!spec.order.is_empty() || !catalog.sort_enabled())
                || (matches!(node, LogicalOperator::Scan { .. }) && !catalog.sort_enabled()
                    && spec.group_sets.is_empty() && !spec.group_keys.is_empty()
                    && spec.can_hash_group_inputs())
                || spec.groups_expanded_rows()
                || (!spec.group_keys.is_empty() && spec.group_sets.is_empty() && spec.order.is_empty()
                    && spec.can_hash_group_inputs()
                    && spec.projection.iter().any(|t| t.expression.contains_set_returning_call()))
                || (matches!(node, LogicalOperator::FunctionScan { .. })
                    && !spec.group_keys.is_empty() && spec.can_hash_group_inputs()
                    && spec.order.first().is_none_or(|key| !spec.group_keys.iter().any(|group| group.expression == key.expression)))
                || (group_parameters && spec.order.is_empty() && spec.can_hash_group_inputs())
                // A whole-input window cannot exploit an ordering of the
                // grouping keys. Avoid sorting just to produce the groups.
                || (!spec.group_keys.is_empty() && spec.order.is_empty()
                    && spec.projection.iter().any(|t| matches!(&t.expression, query::Expr::Window(w)
                        if w.specification.partition.is_empty() && w.specification.order.is_empty()))));
    if catalog.hash_aggregation_enabled()
        && spec.group_keys.len() > 1
        && spec.group_sets.is_empty()
        && spec.order.is_empty()
        && spec.can_hash_group_inputs()
        && !spec.group_parameters
        && spec.projection.iter().all(|t| {
            matches!(
                t.expression,
                query::Expr::Column(_) | query::Expr::Aggregate(_)
            )
        })
    {
        reduce(node, catalog, &spec, &mut strategy, &mut hash_group)?;
    }
    let (node, filtered) = match node {
        LogicalOperator::Filter { input, predicates } => (input.as_ref(), !predicates.is_empty()),
        node => (node, false),
    };
    if !catalog.hash_aggregation_enabled()
        && matches!(node, LogicalOperator::Scan { .. })
        && spec.group_keys.len() > 1
        && spec.group_sets.is_empty()
        && !spec.order.is_empty()
        && !spec.group_parameters
        && spec.projection.iter().all(|t| {
            matches!(
                t.expression,
                query::Expr::Column(_) | query::Expr::Aggregate(_)
            )
        })
    {
        reduce(node, catalog, &spec, &mut strategy, &mut hash_group)?;
    }
    if matches!(node, LogicalOperator::Scan { .. }) && !spec.having.is_empty() {
        restrict(catalog, &spec, &mut strategy, &mut hash_group)?;
        // The scan restriction is visible only after peeling Filter.
        // Without a required order, group filtered input without sorting.
        hash_group |= catalog.hash_aggregation_enabled()
            && spec.order.is_empty()
            && !spec.group_keys.is_empty()
            && spec.group_sets.is_empty()
            && (filtered || strategy.fixed_group)
            && spec.can_hash_group_inputs();
    }
    if hash_group && sets.is_empty() && !keys.is_empty()
        && input::hashable(catalog, columns, keys, strategy.hash_record) {
        strategy.method = AggregateMethod::Hash;
    }
    Ok(strategy)
}

fn column(e: &Expr) -> Option<&Var> {
    match e {
        Expr::Column(ColumnRef::Column(var)) => Some(var),
        _ => None,
    }
}

fn reduce<C: Statistics>(
    node: &LogicalOperator<'_>,
    catalog: &C,
    spec: &Grouping<'_, '_>,
    strategy: &mut AggregateStrategy,
    hash_group: &mut bool,
) -> Result<(), C::Error> {
    let vars = spec
        .group_keys
        .iter()
        .map(|k| match &k.expression {
            Expr::OutputRef { index, .. } => column(&spec.projection.get(index.0)?.expression),
            e => column(e),
        })
        .collect::<Option<Vec<_>>>();
    let Some(vars) = vars else { return Ok(()) };
    let mut drop = Vec::new();
    let mut visit = |scan: &LogicalOperator<'_>| -> Result<(), C::Error> {
        let LogicalOperator::Scan {
            relation, table, ..
        } = scan
        else {
            return Ok(());
        };
        let fields = vars
            .iter()
            .enumerate()
            .filter_map(|(pos, var)| {
                if var.relation != *relation {
                    return None;
                }
                Some((pos, var.catalog_id()?.0))
            })
            .collect::<Vec<_>>();
        if fields.len() > 1 {
            let ids = fields.iter().map(|(_, id)| *id).collect::<Vec<_>>();
            if let Some(key) = catalog.grouping_key(table, &ids)? {
                drop.extend(
                    fields
                        .iter()
                        .filter(|(_, id)| !key.contains(id))
                        .map(|(pos, _)| *pos),
                );
            }
        }
        Ok(())
    };
    match node {
        LogicalOperator::Scan { .. } => visit(node)?,
        LogicalOperator::Join {
            left,
            right,
            kind,
            conditions,
            ..
        } => {
            // A NULL-extended row need not have a matching base row.
            if !matches!(kind, JoinKind::Right | JoinKind::Full) {
                visit(left)?;
            }
            if !matches!(kind, JoinKind::Left | JoinKind::Full) {
                visit(right)?;
            }
            if matches!(kind, JoinKind::Inner | JoinKind::Straight) {
                for cond in conditions {
                    let Predicate::Compare {
                        operator,
                        left,
                        right,
                        ..
                    } = cond
                    else {
                        continue;
                    };
                    if crate::access::key_comparison(*operator) != Some(Comparison::Eq) {
                        continue;
                    }
                    let (Some(a), Some(b)) = (column(left), column(right)) else {
                        continue;
                    };
                    if a.column_type.sql_type != b.column_type.sql_type {
                        continue;
                    }
                    let (Some(i), Some(j)) = (
                        vars.iter().position(|v| *v == a),
                        vars.iter().position(|v| *v == b),
                    ) else {
                        continue;
                    };
                    if i != j && !drop.contains(&i) && !drop.contains(&j) {
                        drop.push(i.max(j));
                    }
                }
            }
        }
        _ => return Ok(()),
    }
    if drop.len() < vars.len() {
        *hash_group = catalog.hash_aggregation_enabled();
        strategy.dependent_keys = drop;
    }
    Ok(())
}

/// A record image operator can distinguish two representations of the
/// same logical group. Only logical equality to a constant fixes its key.
fn restrict<C: Statistics>(
    catalog: &C,
    spec: &Grouping<'_, '_>,
    strategy: &mut AggregateStrategy,
    hash_group: &mut bool,
) -> Result<(), C::Error> {
    let [key] = spec.group_keys else {
        return Ok(());
    };
    if !spec.group_sets.is_empty() || spec.group_parameters || !spec.order.is_empty() {
        return Ok(());
    }
    let expr = match &key.expression {
        Expr::OutputRef { index, .. } => &spec.projection[index.0].expression,
        e => e,
    };
    let Some(var) = column(expr) else {
        return Ok(());
    };
    let ty = &var.column_type.sql_type;
    if !ty.is_composite() {
        return Ok(());
    }
    if matches!(spec.having, [filter] if filter.fixes_record_key(expr)) {
        strategy.fixed_group = true;
        return Ok(());
    }
    if catalog.hash_aggregation_enabled()
        && spec.can_hash_group_inputs()
        && catalog.hashable_record(ty.oid())?
    {
        *hash_group = true;
        strategy.hash_record = true;
    }
    Ok(())
}

pub fn group_sequence(count: usize, preferred: impl Iterator<Item = usize>) -> Vec<usize> {
    let mut seen = vec![false; count];
    let mut sequence = Vec::with_capacity(count);
    for index in preferred.chain(0..count) {
        if !seen[index] {
            seen[index] = true;
            sequence.push(index);
        }
        if sequence.len() == count {
            break;
        }
    }
    sequence
}
