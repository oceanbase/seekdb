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

//! Plan one query block without flattening its input or crossing a subquery.

use optimizer::{LogicalOperator, RowLimit, Unsupported};
use query::{Predicate, SortKey, TargetEntry};

/// The input tree still owns its filters, joins, locks and subqueries.
/// These upper operations can share a projection and ordering keys.
pub(super) struct Block<'sql> {
    pub input: LogicalOperator<'sql>,
    pub projection: Vec<TargetEntry<'sql>>,
    pub final_outputs: Vec<usize>,
    pub aggregate: optimizer::physical_planner::aggregate::AggregateStrategy,
    pub group_sets: Vec<Vec<usize>>,
    pub group_keys: Vec<SortKey>,
    pub having: Vec<Predicate>,
    pub distinct: Option<optimizer::physical_planner::distinct::DistinctStrategy>,
    pub requested_order: usize,
    pub distinct_on: usize,
    pub order: Vec<SortKey>,
    pub input_order: Vec<usize>,
    pub union_order: Option<Box<optimizer::physical_planner::order::Merge>>,
    pub limit: RowLimit,
}

impl<'sql> Block<'sql> {
    pub fn split(mut node: LogicalOperator<'sql>) -> Result<Self, Unsupported> {
        let mut limit = RowLimit::default();
        if let LogicalOperator::Limit {
            input,
            limit: bounds,
        } = node
        {
            limit = bounds;
            node = *input;
        }
        let mut order = Vec::new();
        let mut union_order = None;
        let mut input_order = Vec::new();
        if let LogicalOperator::Order {
            input,
            keys,
            strategy,
        } = node
        {
            use optimizer::physical_planner::OrderStrategy;
            match strategy.ok_or(Unsupported)? {
                OrderStrategy::Input => input_order.extend(0..keys.len()),
                OrderStrategy::Sort => {}
                OrderStrategy::Merge(path) => union_order = Some(path),
            }
            order = keys;
            node = *input;
        }
        let mut distinct = None;
        let mut distinct_on = 0;
        let mut requested_order = 0;
        if let LogicalOperator::Distinct {
            input,
            prefix,
            requested_order: requested,
            strategy,
            ..
        } = node
        {
            distinct_on = prefix;
            requested_order = requested;
            distinct = Some(strategy.ok_or(Unsupported)?);
            node = *input;
        }
        if let LogicalOperator::Project {
            join_scope: optimizer::JoinScope::Ordered(order),
            input,
            columns,
            ..
        } = &mut node
        {
            bind_ranges(order, input, columns)?;
        }
        let mut aggregate = optimizer::physical_planner::aggregate::AggregateStrategy::default();
        if let LogicalOperator::Window{strategy,..}=&mut node{
            aggregate.windows=strategy.take().ok_or(Unsupported)?;
        }
        let (input, projection, final_outputs, group_keys, group_sets, having) = match node {
            LogicalOperator::Aggregate {
                strategy,
                input,
                having,
                keys,
                sets,
                columns,
                ..
            } => {
                aggregate = strategy.ok_or(Unsupported)?;
                (input, columns, Vec::new(), keys, sets, having)
            }
            LogicalOperator::Project {
                input,
                columns,
                final_outputs,
                ..
            }
            | LogicalOperator::Window {
                strategy:_,
                input,
                columns,
                final_outputs,
            } => (
                input,
                columns,
                final_outputs,
                Vec::new(),
                Vec::new(),
                Vec::new(),
            ),
            _ => return Err(Unsupported),
        };
        let block = Self {
            input: *input,
            projection,
            aggregate,
            final_outputs,
            group_keys,
            group_sets,
            having,
            distinct,
            distinct_on,
            requested_order,
            order,
            input_order,
            union_order,
            limit,
        };
        Ok(block)
    }
}

/// Join enumeration leaves range numbers in declaration order. Translate
/// them exactly once, as this block is consumed by the slot binder. Inline
/// inputs own a separate name space, including view-local filters.
fn bind_ranges(
    order: &[query::RelationIndex],
    input: &mut LogicalOperator<'_>,
    columns: &mut [TargetEntry<'_>],
) -> Result<(), Unsupported> {
    use query::{ColumnRef, Expr, RelationIndex, Var};
    let mut positions = vec![None; order.len()];
    for (position, range) in order.iter().enumerate() {
        if positions
            .get_mut(range.0)
            .ok_or(Unsupported)?
            .replace(RelationIndex(position))
            .is_some()
        {
            return Err(Unsupported);
        }
    }
    let mut valid = true;
    let mut bind = |mut var: Var, levels: usize| {
        if levels != 0 {
            return None;
        }
        let Some(Some(range)) = positions.get(var.relation.0) else {
            valid = false;
            return None;
        };
        var.relation = *range;
        Some(Expr::Column(ColumnRef::Column(var)))
    };
    for target in columns {
        target.expression.substitute_columns(&mut bind);
    }
    fn bind_input(
        node: &mut LogicalOperator<'_>,
        order: &[RelationIndex],
        position: &mut usize,
        bind: &mut dyn FnMut(Var, usize) -> Option<Expr>,
    ) -> Result<(), Unsupported> {
        use LogicalOperator::*;
        match node {
            Filter { predicates, input } => {
                for term in predicates {
                    term.substitute_columns(bind);
                }
                bind_input(input, order, position, bind)?;
            }
            Join {
                left,
                right,
                conditions,
                lock: None,
                on_probes,
                strategy,
                ..
            } if on_probes.is_empty() => {
                if let Some(optimizer::physical_planner::join::JoinStrategy::Equality(keys))=strategy.as_mut().map(|choice|&mut choice.method) {
                    for key in &mut keys.outer {
                        let Some(Expr::Column(ColumnRef::Column(mapped)))=bind(key.clone(),0) else {return Err(Unsupported)};
                        *key=mapped;
                    }
                }
                bind_input(left, order, position, bind)?;
                bind_input(right, order, position, bind)?;
                for term in conditions {
                    term.substitute_columns(bind);
                }
            }
            Scan { relation, .. } if order.get(*position) == Some(relation) => {
                *relation = RelationIndex(*position);
                *position += 1;
            }
            Inline { lateral: false, .. } => *position += 1,
            _ => return Err(Unsupported),
        }
        Ok(())
    }
    let mut count = 0;
    bind_input(input, order, &mut count, &mut bind)?;
    (valid && count == order.len())
        .then_some(())
        .ok_or(Unsupported)
}
