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

//! Resolve the residual join equality separately from the equivalent
//! key chosen to drive the index probe.
use super::*;
use crate::rows::BindingId;
use executor::plan::IndexNestedLoopJoin;

pub(super) fn render(
    access: &Access<'_>,
    ranges: &[Range],
    number: usize,
    j: &IndexNestedLoopJoin<BindingId, catalog::Oid>,
) -> Option<Vec<String>> {
    let [a, b, c] = ranges else { return None };
    let Node::Join {
        method: JoinMethod::HashPairs { widths: (x, y), .. },
        condition,
        ..
    } = j.outer.as_ref()
    else {
        return None;
    };
    let (second, probe, title) = match (j.condition.output, condition.left_nulls) {
        (JoinOutput::Matches, None) => (b, c, "Nested Loop"),
        (JoinOutput::PreserveLeft { .. }, Some(_)) => (c, b, "Nested Loop Left Join"),
        _ => return None,
    };
    let prefix = [a, second].map(|r| Range {
        schema: r.schema.clone(),
        alias: r.alias.clone(),
    });
    let base = subtree(access, &prefix, number, &j.outer)?;
    let value = prefix_key(access, &prefix, number, &j.outer, j.outer_slot.0)?;
    let binding = access.binding(&j.inner.table).ok()?;
    let (_, leaf) = binding.leaves().next()?;
    let index = leaf.logical_indexes().find(|i| i.oid == j.inner.index)?;
    let name = quote(String::from_utf8(index.name.to_vec()).ok()?);
    let probe = nested::numbered(probe, number);
    let relation = probe.relation(access, &j.inner.table, false)?;
    let key = access
        .resolver()
        .ok()?
        .index_definition(index.oid, 1, true)
        .ok()??;
    let path = vec![
        format!("Index Scan using {name} on {relation}"),
        format!("  Index Cond: ({key} = {value})"),
    ];
    let mut lines = vec![title.into()];
    if !j.condition.predicates.is_empty() {
        let field = |slot: usize| {
            if slot < x + y {
                return prefix_key(access, &prefix, number, &j.outer, slot);
            }
            let column = binding.table.codec().columns().get(slot - x - y)?;
            let label = quote(String::from_utf8(column.name.clone()).ok()?);
            Some(format!("{}.{label}", quote(probe.alias.clone())))
        };
        let tests = j
            .condition
            .predicates
            .iter()
            .map(|p| ordered_key::calculation(p, &field))
            .collect::<Option<Vec<_>>>()?;
        lines.push(format!("  Join Filter: {}", conjunction(&tests)));
    }
    child(&mut lines, base);
    child(&mut lines, path);
    Some(lines)
}
