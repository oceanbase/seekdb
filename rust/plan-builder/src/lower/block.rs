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
        if let LogicalOperator::Order { input, keys } = node {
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
        let mut aggregate = Default::default();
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
            limit,
        };
        Ok(block)
    }
}
