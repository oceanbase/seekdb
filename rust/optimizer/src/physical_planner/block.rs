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

//! Collect the unary output operators belonging to a single query block.

use crate::{access::local_relation, LogicalPlan, RowLimit, Unsupported};
use query::{JoinKind, Predicate, SortKey, TargetEntry};

#[derive(Default)]
pub(super) struct ProjectionSpec<'sql> {
    pub projection: Vec<TargetEntry<'sql>>,
    pub filter: Vec<Predicate>,
    pub final_outputs: Vec<usize>,
    pub group_keys: Vec<SortKey>,
    pub having: Vec<Predicate>,
    pub order: Vec<SortKey>,
    pub distinct: bool,
    /// Keep hidden ORDER BY expressions for binding even if no sort is needed.
    pub skip_sort: bool,
}

pub(super) struct Block<'sql> {
    pub source: LogicalPlan<'sql>,
    pub spec: ProjectionSpec<'sql>,
    pub limit: RowLimit,
}

impl<'sql> Block<'sql> {
    pub fn split(mut node: LogicalPlan<'sql>) -> Result<Self, Unsupported> {
        let mut spec = ProjectionSpec::default();
        let mut limit = crate::RowLimit::default();
        // Fuse the block's projection with hidden ordering, grouping and window inputs.
        if let LogicalPlan::Limit { input, limit: bounds } = node {
            limit = bounds;
            node = *input;
        }
        if let LogicalPlan::Order { input, keys } = node {
            spec.order = keys;
            node = *input;
        }
        if let LogicalPlan::Distinct { input } = node {
            spec.distinct = true;
            node = *input;
        }
        match node {
            LogicalPlan::Aggregate { input, keys, columns, having } => {
                spec.having = having;
                spec.group_keys = keys;
                spec.projection = columns;
                node = *input;
            }
            LogicalPlan::Project {
                input,
                columns,
                final_outputs,
            }
            | LogicalPlan::Window {
                input,
                columns,
                final_outputs,
            } => {
                spec.final_outputs = final_outputs;
                spec.projection = columns;
                node = *input;
            }
            _ => return Err(Unsupported),
        }
        spec.filter = node.take_filters();
        Ok(Self {
            source: node,
            spec,
            limit,
        })
    }
}

impl LogicalPlan<'_> {
    /// Strip only adjacent layers, innermost predicates first. A filter on
    /// a join input stays with that input until the join planner consumes it.
    pub(super) fn take_filters(&mut self) -> Vec<Predicate> {
        let mut result = Vec::new();
        while let Self::Filter { input, predicates } = self {
            predicates.append(&mut result);
            result = std::mem::take(predicates);
            *self = std::mem::replace(input.as_mut(), Self::OneRow);
        }
        result
    }

    /// Local comparisons carry their relation identity through join search.
    /// Never lift a predicate across a null-extending join.
    pub(super) fn collect_inner_filters(&mut self, filters: &mut Vec<Predicate>) -> Result<(), Unsupported> {
        let mut node = self;
        while let Self::Join {
            left,
            right,
            kind: JoinKind::Inner,
            ..
        } = node
        {
            right.collect_scan_filters(filters)?;
            node = left;
        }
        node.collect_scan_filters(filters)
    }

    fn collect_scan_filters(&mut self, filters: &mut Vec<Predicate>) -> Result<(), Unsupported> {
        if !matches!(self, Self::Filter { .. }) {
            return Ok(());
        }
        let local = self.take_filters();
        let Self::Scan { relation, .. } = self else {
            return Err(Unsupported);
        };
        if local.iter().any(|p| local_relation(p) != Some(*relation)) {
            return Err(Unsupported);
        }
        if filters.is_empty() {
            *filters = local;
        } else {
            filters.extend(local);
        }
        Ok(())
    }
}
