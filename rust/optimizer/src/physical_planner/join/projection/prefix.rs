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

use super::{Requirements, point::key as field};
use crate::logical_optimizer::scopes::Catalog;
use crate::{LogicalOperator, RowLimit, Statistics, logical_plan::join::plain_scan};
use query::{Comparison, Expr, JoinKind, Predicate};
use sql_types::query::SortComparison;

#[derive(Clone, Copy)]
pub struct Prefix {
    pub index: sql_types::Oid,
    pub count: u64,
}

impl Prefix {
    pub(super) fn choose<C: Statistics>(
        catalog: &mut C,
        node: &LogicalOperator<'_>,
        spec: &Requirements<'_>,
        limit: RowLimit,
    ) -> Result<Option<Self>, C::Error> {
        let Some(count) = limit.count.and_then(|n| n.checked_add(limit.offset)) else {
            return Ok(None);
        };
        let [order] = spec.order else {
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
        let LogicalOperator::Join {
            left,
            right,
            kind: JoinKind::Left,
            conditions,
            on_probes,
            lock: None,
            ..
        } = node
        else {
            return Ok(None);
        };
        let [
            test @ Predicate::Compare {
                left: a,
                right: b,
                operator,
                comparison_type: query::ComparisonType::Value,
            },
        ] = conditions.as_slice()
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
        for target in spec.projection {
            match field(&target.expression) {
                Some((0, id)) => required.push(id),
                Some((1, _)) => (),
                _ => return Ok(None),
            }
        }
        let LogicalOperator::Scan { table, .. } = left.as_ref() else {
            return Ok(None);
        };
        if !catalog
            .analyzed_rows(table)?
            .is_some_and(|rows| rows > count as f32 * 8.)
            || catalog.grouping_key(table, &[key])?.is_none()
        {
            return Ok(None);
        }
        let LogicalOperator::Scan { table: detail, .. } = right.as_ref() else {
            return Ok(None);
        };
        // The driver limit can suppress evaluation of both scan policies.
        let facts = catalog.scope_catalog();
        if !facts.repeatable_scan(table.id, table.only)?
            || !facts.repeatable_scan(detail.id, detail.only)?
        {
            return Ok(None);
        }
        catalog.prepare_access(table, &[])?;
        Ok(catalog
            .ordered_access(table, &[key], &required, true)?
            .filter(|path| !path.fetch_heap && path.positions == [0])
            .map(|path| Self {
                index: path.index,
                count,
            }))
    }
}
