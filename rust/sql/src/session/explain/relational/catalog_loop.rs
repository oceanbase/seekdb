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

//! Explain catalog probes from their selected index descriptors and
//! forwarded input slots, including secondary and clustered accesses.
use super::*;

pub(in crate::session::explain) struct Labels {
    outer: Range,
    inner: Range,
}

fn index(
    access: &Access<'_>,
    table: &BindingId,
    id: catalog::Oid,
) -> Option<(String, &'static [&'static str])> {
    let binding = access.binding(table).ok()?;
    let descriptor = binding.table.logical_indexes().find(|d| d.oid == id)?;
    let name = quote(String::from_utf8(descriptor.name.to_vec()).ok()?);
    Some((name, binding.table.catalog_index_keys(id)?))
}

impl Labels {
    pub(super) fn capture(q: &Query<'_>, verbose: bool) -> Option<Self> {
        if verbose || q.filter.len() != 2 || !q.subqueries.is_empty() {
            return None;
        }
        let [source, right] = q.relations.as_slice() else {
            return None;
        };
        let mut left = source;
        while let RangeTableEntry::Derived { query, .. } = left {
            let [source] = query.relations.as_slice() else {
                return None;
            };
            left = source;
        }
        if left.named_table()?.id >= catalog::Oid::FIRST_USER
            || right.named_table()?.id >= catalog::Oid::FIRST_USER
        {
            return None;
        }
        Some(Self {
            outer: Range::new(left)?,
            inner: Range::new(right)?,
        })
    }

    pub(super) fn render(self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        let Node::Filter { input, predicates } = node else {
            return None;
        };
        if predicates.len() != 2 {
            return None;
        }
        let Node::IndexNestedLoopJoin(join) = input.as_ref() else {
            return None;
        };
        let suffix = join.suffix?;
        let key = ordered::input_name(access, &join.outer, join.outer_slot.0)?;
        let mut outer = join.outer.as_ref();
        while let Node::Projection { input, .. } = outer {
            outer = input;
        }
        let Node::Scan {
            table,
            access:
                ScanAccess::Secondary {
                    index: id,
                    key: plan::IndexSearch::Tuple(search),
                },
        } = outer
        else {
            return None;
        };
        let [value] = search.bound.as_slice() else {
            return None;
        };
        let text = std::str::from_utf8(value.as_bytes().ok()??)
            .ok()?
            .replace('\'', "''");
        let (outer_index, outer_keys) = index(access, table, *id)?;
        let name = quote(outer_keys.first()?.to_string());
        let (inner_index, [first, second]) = index(access, &join.inner.table, join.inner.index)?
        else {
            return None;
        };
        let outer = self.outer.relation(access, table, false)?;
        let inner = self.inner.relation(access, &join.inner.table, false)?;
        let first = quote(first.to_string());
        let second = quote(second.to_string());
        let alias = quote(self.outer.alias);
        Some(vec![
            "Nested Loop".into(),
            format!("  ->  Index Scan using {outer_index} on {outer}"),
            format!("        Index Cond: ({name} = '{text}'::name)"),
            format!("  ->  Index Scan using {inner_index} on {inner}"),
            format!("        Index Cond: (({first} = {alias}.{key}) AND ({second} = {suffix}))"),
        ])
    }
}
