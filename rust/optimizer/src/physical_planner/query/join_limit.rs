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

//! Bound the preserved input of an ordered LEFT JOIN. Each driver row
//! produces at least one output, so the first offset + count rows suffice.
//! Keep the final sort and page for fan-out and join order changes.

use super::{merge_group, shape::int4_key as field, LogicalPlan, PlanCatalog, ProjectionSpec};
use crate::{logical_plan::join::plain_scan, RowLimit};
use physical_plan::{
    JoinMethod, JoinOutput, Operator as Node, OperatorKind, PrimaryKeySelection, PrimaryScan, ScanAccess,
};
use query::{Comparison, Expr, JoinKind, Predicate};
use sql_types::query::SortComparison;

pub(super) struct Prefix {
    key: u64,
    required: Vec<u64>,
    count: u64,
}

impl Prefix {
    pub(super) fn choose<C: PlanCatalog>(
        catalog: &C,
        node: &LogicalPlan<'_>,
        spec: &ProjectionSpec<'_>,
        limit: RowLimit,
    ) -> Result<Option<Self>, C::Error> {
        let Some(count) = limit.count.and_then(|n| n.checked_add(limit.offset)) else {
            return Ok(None);
        };
        let [order] = spec.order.as_slice() else {
            return Ok(None);
        };
        if count == 0
            || order.descending
            || order.nulls_first
            || order.comparison != SortComparison::Default
            || !spec.filter.is_empty()
            || spec.distinct
            || !spec.group_keys.is_empty()
            || !spec.group_sets.is_empty()
            || !spec.having.is_empty()
            || !catalog.index_scans_enabled()
        {
            return Ok(None);
        }
        let LogicalPlan::Join {
            left,
            right,
            kind: JoinKind::Left,
            conditions,
            on_probes,
            lock: None,
        } = node
        else {
            return Ok(None);
        };
        let [test @ Predicate::Compare {
            left: a,
            right: b,
            operator,
            comparison_type: query::ComparisonType::Value,
        }] = conditions.as_slice()
        else {
            return Ok(None);
        };
        if !on_probes.is_empty()
            || !plain_scan(left, 0)
            || !plain_scan(right, 1)
            || !test.is_immutable()
            || crate::access::key_comparison(*operator) != Some(Comparison::Eq)
        {
            return Ok(None);
        }
        let join_key = match (field(a), field(b)) {
            (Some((0, k)), Some((1, _))) | (Some((1, _)), Some((0, k))) => k,
            _ => return Ok(None),
        };
        let sort = match &order.expression {
            Expr::OutputRef { index, .. } => spec.projection.get(index.0).map(|p| &p.expression),
            e => Some(e),
        };
        let Some((0, key)) = sort.and_then(field) else {
            return Ok(None);
        };
        let mut required = vec![key, join_key];
        for target in &spec.projection {
            match field(&target.expression) {
                Some((0, id)) => required.push(id),
                Some((1, _)) => (),
                _ => return Ok(None),
            }
        }
        let LogicalPlan::Scan { table, .. } = left.as_ref() else {
            return Ok(None);
        };
        if !catalog
            .analyzed_rows(table)?
            .is_some_and(|rows| rows > count as f32 * 8.)
            || catalog.grouping_key(table, &[key])?.is_none()
        {
            return Ok(None);
        }
        Ok(Some(Self {
            key,
            required,
            count,
        }))
    }

    pub(super) fn apply<C: PlanCatalog>(
        self,
        catalog: &C,
        node: &mut Node<C::Table, C::Index>,
    ) -> Result<(), C::Error> {
        let OperatorKind::Join {
            outer,
            condition,
            method:
                JoinMethod::NestedLoop { .. } | JoinMethod::Hash { .. } | JoinMethod::HashPairs { .. },
            ..
        } = &mut node.kind
        else {
            return Ok(());
        };
        if !matches!(condition.output, JoinOutput::PreserveLeft { .. })
            || condition.left_nulls.is_some()
        {
            return Ok(());
        }
        let OperatorKind::Scan { table, access } = &mut outer.kind else {
            return Ok(());
        };
        if !matches!(
            access,
            ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Full))
        ) {
            return Ok(());
        }
        let Some(index) = catalog
            .covering_index(table, &[self.key], &self.required)?
            .filter(|path| !path.fetch_heap && path.positions == [0])
        else {
            return Ok(());
        };
        *access = merge_group::scan(index);
        let input = std::mem::replace(outer, Box::new(Node::draft(OperatorKind::OneRow)));
        **outer = Node::draft(OperatorKind::Limit {
            input,
            count: self.count,
            offset: 0,
        });
        Ok(())
    }
}
