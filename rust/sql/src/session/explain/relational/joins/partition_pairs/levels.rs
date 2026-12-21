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

//! A partitionwise join numbers each input tree separately. A retained
//! append consumes a range-table entry before its children.
use super::*;

pub(super) fn key(
    access: &Access<'_>,
    mut node: &Node,
    mut slot: usize,
    label: String,
) -> Option<String> {
    loop {
        if let Some((input, items)) = singleton::items(node) {
            let ProjectionItem::Forward(i) = items.get(slot)? else {
                return None;
            };
            slot = i.0;
            node = input;
            continue;
        }
        match node {
            Node::Filter { input, .. } => node = input,
            Node::Append { children } => node = children.first()?,
            Node::Scan { table, .. } => {
                let binding = access.binding(table).ok()?;
                let ty = &binding
                    .table
                    .codec()
                    .columns()
                    .get(slot)?
                    .column_type
                    .sql_type;
                return Some(if ty.oid() == sql_types::Oid::VARCHAR {
                    format!("({label})::text")
                } else {
                    label
                });
            }
            _ => return None,
        }
    }
}

fn input(
    access: &Access<'_>,
    range: &Range,
    node: &Node,
    start: usize,
    slot: usize,
) -> Option<(Vec<String>, String, usize)> {
    if let Node::Append { children } = node {
        let mut lines = vec!["Append".into()];
        let mut label = None;
        for (i, n) in children.iter().enumerate() {
            let (branch, term) = leaf(access, range, start + 1 + i, n, slot)?;
            label.get_or_insert(term);
            child(&mut lines, branch);
        }
        Some((
            lines,
            key(access, node, slot, label?)?,
            start + 1 + children.len(),
        ))
    } else {
        let (lines, label) = leaf(access, range, start, node, slot)?;
        Some((lines, key(access, node, slot, label)?, start + 1))
    }
}

pub(super) fn render(
    access: &Access<'_>,
    ranges: &[Range],
    node: &Node,
    next: &mut [usize; 2],
) -> Option<Vec<String>> {
    let [left, right] = ranges else { return None };
    let Node::Join {
        outer,
        inner: Inner::Query(plan),
        method: JoinMethod::HashPairs {
            keys, build_left, ..
        },
        condition: c,
    } = node
    else {
        return None;
    };
    if c.lateral || !c.predicates.is_empty() || !c.on_probes.is_empty() {
        return None;
    }
    let title =
        match (c.output, c.left_nulls, *build_left) {
            (JoinOutput::Matches, None, _) => "Hash Join",
            (JoinOutput::PreserveLeft { .. }, Some(_), _) => "Hash Full Join",
            (JoinOutput::PreserveLeft { .. }, None, false)
            | (JoinOutput::Matches, Some(_), true) => "Hash Left Join",
            (JoinOutput::PreserveLeft { .. }, None, true)
            | (JoinOutput::Matches, Some(_), false) => "Hash Right Join",
            _ => return None,
        };
    let mut clauses = vec![];
    let mut scans = None;
    for (l, r) in keys {
        let (a, x, i) = input(access, left, outer, next[0], l.0)?;
        let (b, y, j) = input(access, right, &plan.root, next[1], r.0)?;
        let (probe, x, build, y) = if *build_left {
            (b, y, a, x)
        } else {
            (a, x, b, y)
        };
        clauses.push(format!("({x} = {y})"));
        scans = Some((probe, build, [i, j]));
    }
    let (probe, build, end) = scans?;
    *next = end;
    let mut lines = vec![
        title.into(),
        format!("  Hash Cond: {}", conjunction(&clauses)),
    ];
    child(&mut lines, probe);
    let mut hash = vec!["Hash".into()];
    child(&mut hash, build);
    child(&mut lines, hash);
    Some(lines)
}
