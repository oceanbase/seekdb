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

use crate::{LogicalPlan, RowLimit, Unsupported};
use query::{Predicate, SortKey, TargetEntry};

/// The input tree still owns its filters, joins, locks and subqueries.
/// These upper operations can share a projection and ordering keys.
pub struct Block<'sql> {
    pub join_scope: crate::JoinScope,
    pub input: LogicalPlan<'sql>,
    pub projection: Vec<TargetEntry<'sql>>,
    pub final_outputs: Vec<usize>,
    pub group_sets: Vec<Vec<usize>>,
    pub group_keys: Vec<SortKey>,
    pub having: Vec<Predicate>,
    pub distinct: bool,
    pub hash_distinct: bool,
    pub requested_order: usize,
    pub distinct_on: usize,
    pub order: Vec<SortKey>,
    pub limit: RowLimit,
}

impl<'sql> Block<'sql> {
    pub fn split(mut node: LogicalPlan<'sql>, hash_enabled: bool) -> Result<Self, Unsupported> {
        let join_scope = match &node {
            LogicalPlan::Project { join_scope, .. } => *join_scope,
            _ => crate::JoinScope::Fixed,
        };
        let mut limit = RowLimit::default();
        if let LogicalPlan::Limit {
            input,
            limit: bounds,
        } = node
        {
            limit = bounds;
            node = *input;
        }
        let mut order = Vec::new();
        if let LogicalPlan::Order { input, keys } = node {
            order = keys;
            node = *input;
        }
        let distinct = matches!(node, LogicalPlan::Distinct { .. });
        let mut distinct_on = 0;
        let mut requested_order = 0;
        let mut hash_distinct = false;
        if let LogicalPlan::Distinct {
            input,
            prefix,
            requested_order: requested,
            unordered_consumer,
        } = node
        {
            distinct_on = prefix;
            requested_order = requested;
            hash_distinct = unordered_consumer && hash_enabled;
            node = *input;
        }
        let (input, projection, final_outputs, group_keys, group_sets, having) = match node {
            LogicalPlan::Aggregate {
                input,
                having,
                keys,
                sets,
                columns,
            } => (input, columns, Vec::new(), keys, sets, having),
            LogicalPlan::Project {
                input,
                columns,
                final_outputs,
                ..
            }
            | LogicalPlan::Window {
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
        let mut block = Self {
            join_scope,
            input: *input,
            projection,
            final_outputs,
            group_keys,
            group_sets,
            having,
            distinct,
            hash_distinct,
            distinct_on,
            requested_order,
            order,
            limit,
        };
        if distinct
            && distinct_on == 0
            && !hash_enabled
            && matches!(
                block.input,
                LogicalPlan::Scan { .. } | LogicalPlan::Inline { .. }
            )
            && block
                .projection
                .iter()
                .all(|t| matches!(t.expression, query::Expr::Column(_)))
        {
            block.complete_distinct_order();
        }
        Ok(block)
    }

    fn complete_distinct_order(&mut self) {
        // For sorted plain DISTINCT, every projected column is a group
        // key. Complete any explicit order before matching the input path.
        self.requested_order = self.order.len();
        for (i, item) in self.projection.iter().enumerate() {
            if !self.order.iter().any(|key| {
                crate::key_output(&self.projection, &key.expression).is_some_and(|slot| {
                    slot == i || self.projection[slot].expression == item.expression
                })
            }) {
                self.order.push(query::SortKey {
                    comparison: sql_types::query::SortComparison::Default,
                    expression: item.expression.clone(),
                    descending: false,
                    nulls_first: false,
                });
            }
        }
        self.distinct_on = self.order.len();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splitting_keeps_the_source_tree_and_distinct_requirements() {
        let project = LogicalPlan::Project {
            join_scope: crate::JoinScope::Fixed,
            input: Box::new(LogicalPlan::Filter {
                input: Box::new(LogicalPlan::OneRow),
                predicates: vec![Predicate::Truth(query::Expr::Boolean(true))],
            }),
            columns: vec![],
            final_outputs: vec![],
        };
        let distinct = LogicalPlan::Distinct {
            input: Box::new(project),
            prefix: 0,
            requested_order: 0,
            unordered_consumer: true,
        };
        let block = Block::split(
            LogicalPlan::Limit {
                input: Box::new(distinct),
                limit: RowLimit {
                    count: Some(4),
                    offset: 2,
                },
            },
            true,
        )
        .unwrap();
        assert!(block.distinct && block.hash_distinct);
        assert_eq!((block.limit.count, block.limit.offset), (Some(4), 2));
        assert!(
            matches!(block.input, LogicalPlan::Filter { input, predicates }
            if matches!(*input, LogicalPlan::OneRow) && predicates.len() == 1)
        );
    }
}
