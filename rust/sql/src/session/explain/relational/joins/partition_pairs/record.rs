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

//! Show parent-typed record keys evaluated over complete leaf appends.
use super::*;
use scalar::InputSlot;

fn side(
    access: &Access<'_>,
    range: &Range,
    node: &Node,
    keys: [InputSlot; 2],
) -> Option<(Vec<String>, [String; 2])> {
    let Node::Sort {
        input, keys: sort, ..
    } = node
    else {
        return None;
    };
    if sort.len() != keys.len()
        || !sort
            .iter()
            .zip(keys)
            .all(|(s, k)| s.slot == k && !s.descending && !s.nulls_first)
    {
        return None;
    }
    let (append, items) = singleton::items(input)?;
    let Node::Append { children } = append else {
        return None;
    };
    let Node::Scan { table, .. } = children.first()? else {
        return None;
    };
    let parent = access.resolve(table).ok()?;
    let [col, record] = keys;
    let ProjectionItem::Forward(i) = items.get(col.0)? else {
        return None;
    };
    let ProjectionItem::Compute { expr, .. } = items.get(record.0)? else {
        return None;
    };
    let Kind::Convert { input } = expr.kind() else {
        return None;
    };
    let Kind::Record { inputs, .. } = input.kind() else {
        return None;
    };
    let fields = parent.codec().columns();
    if !inputs
        .iter()
        .map(|arg| arg.input_slot().map(|s| s.0))
        .eq(fields
            .iter()
            .enumerate()
            .filter(|(_, c)| c.visibility == catalog_types::ColumnVisibility::Visible)
            .map(|(i, _)| Some(i)))
    {
        return None;
    }
    let (scans, name) = leaf(access, range, 0, append, i.0)?;
    let value = format!(
        "(((({}.*)::{}))::text)",
        quote(range.alias.clone()),
        quote(parent.name.clone())
    );
    let mut result = vec!["Result".into()];
    child(&mut result, scans);
    let mut lines = vec!["Sort".into(), format!("  Sort Key: {name}, {value}")];
    child(&mut lines, result);
    Some((lines, [name, value]))
}
pub(super) fn render(access: &Access<'_>, ranges: &[Range], node: &Node) -> Option<Vec<String>> {
    let [a, b] = ranges else { return None };
    let Node::Join {
        outer,
        inner: Inner::Query(inner),
        method: JoinMethod::Merge { keys },
        condition,
        ..
    } = node
    else {
        return None;
    };
    if condition.output != JoinOutput::Matches
        || !condition.predicates.is_empty()
        || condition.left_nulls.is_some()
    {
        return None;
    }
    let [(x, y), (l, r)] = keys.as_slice() else {
        return None;
    };
    let (left, [i, p]) = side(access, a, outer, [*x, *l])?;
    let (right, [j, q]) = side(access, b, &inner.root, [*y, *r])?;
    let mut lines = vec![
        "Merge Join".into(),
        format!("  Merge Cond: (({i} = {j}) AND ({p} = {q}))"),
    ];
    child(&mut lines, left);
    child(&mut lines, right);
    Some(lines)
}
