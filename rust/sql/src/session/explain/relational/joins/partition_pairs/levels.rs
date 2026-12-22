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

pub(super) struct Driver<'a> {
    pub range: &'a Range,
    pub node: &'a Node,
    pub number: usize,
    pub width: usize,
}

impl Driver<'_> {
    pub(super) fn restrictions(
        &self,
        access: &Access<'_>,
        scan: &Node,
        tests: &[std::sync::Arc<scalar::PhysicalExpr>],
    ) -> Option<String> {
        let mut parts = vec![];
        for p in tests {
            let text = predicate(p, &|i| {
                if i < self.width {
                    let label = leaf(access, self.range, self.number, self.node, i)?.1;
                    key(access, self.node, i, label)
                } else {
                    let i = i - self.width;
                    key(access, scan, i, ordered::input_name(access, scan, i)?)
                }
            })?;
            parts.push(text);
        }
        Some(conjunction(&parts))
    }
}

fn scan(
    access: &Access<'_>,
    range: &Range,
    number: usize,
    n: &Node,
    slot: usize,
    driver: Option<&Driver<'_>>,
) -> Option<(Vec<String>, String)> {
    let Some(driver) = driver else {
        let (lines, label) = leaf(access, range, number, n, slot)?;
        return Some((lines, key(access, n, slot, label)?));
    };
    let (input, items) = singleton::items(n)?;
    let ProjectionItem::Forward(i) = items.get(slot)? else {
        return None;
    };
    let slot = i.0.checked_sub(driver.width)?;
    let Node::Filter { input, predicates } = input else {
        return None;
    };
    let Node::BindOuter { input } = input.as_ref() else {
        return None;
    };
    let (mut lines, label) = leaf(access, range, number, input, slot)?;
    lines.push(format!(
        "  Filter: {}",
        driver.restrictions(access, input, predicates)?
    ));
    Some((lines, key(access, input, slot, label)?))
}

fn input(
    access: &Access<'_>,
    range: &Range,
    node: &Node,
    driver: Option<&Driver<'_>>,
    start: usize,
    slot: usize,
) -> Option<(Vec<String>, String, usize)> {
    if start == 0 && driver.is_none() {
        let (lines, term) = scan(access, range, 0, node, slot, None)?;
        return Some((lines, term, 0));
    }
    if let Node::Append { children } = node {
        let mut lines = vec!["Append".into()];
        let mut label = None;
        for (i, n) in children.iter().enumerate() {
            let (branch, term) = scan(access, range, start + 1 + i, n, slot, driver)?;
            label.get_or_insert(term);
            child(&mut lines, branch);
        }
        Some((lines, label?, start + 1 + children.len()))
    } else {
        let (lines, label) = scan(access, range, start, node, slot, driver)?;
        Some((lines, label, start + 1))
    }
}

pub(super) fn global(access: &Access<'_>, ranges: &[Range], node: &Node) -> Option<Vec<String>> {
    let join = if let Node::Filter { input, .. } = node {
        input.as_ref()
    } else {
        node
    };
    let Node::Join {
        outer,
        inner: Inner::Query(inner),
        ..
    } = join
    else {
        return None;
    };
    if !matches!(outer.as_ref(), Node::Append { .. })
        && !matches!(inner.root, Node::Append { .. })
        && !matches!(join,Node::Join{method:JoinMethod::HashPairs{keys,..},..} if keys.len()>1)
    {
        return None;
    }
    hash(access, ranges, node, &mut [0, 0], None)
}

pub(super) fn render(
    access: &Access<'_>,
    ranges: &[Range],
    node: &Node,
    number: usize,
    next: &mut [usize; 2],
) -> Option<Vec<String>> {
    if let Some(lines) = star::small(access, ranges, node, next[0]) {
        next[0] += 1;
        next[1] += 1;
        return Some(lines);
    }
    if let [a, rest @ ..] = ranges {
        if let Some((outer, inner, c)) = singleton::nested(node) {
            if !matches!(c.output, JoinOutput::PreserveLeft { .. })
                || !c.lateral
                || !c.predicates.is_empty()
                || !c.on_probes.is_empty()
                || c.left_nulls.is_some()
            {
                return None;
            }
            let Node::BindOuter { input } = project(inner) else {
                return None;
            };
            let base = match outer {
                Node::Filter { input, .. } => input.as_ref(),
                n => n,
            };
            let Node::Scan { table, .. } = base else {
                return None;
            };
            let driver = Driver {
                range: a,
                number,
                node: outer,
                width: scan_width(&access.resolve(table).ok()?),
            };
            let scan = leaf(access, a, number, outer, 0)?.0;
            let join = hash(access, rest, input, next, Some(&driver))?;
            return Some(scope::join("Nested Loop Left Join", None, scan, join));
        }
    }
    hash(access, ranges, node, next, None)
}

fn hash(
    access: &Access<'_>,
    ranges: &[Range],
    node: &Node,
    next: &mut [usize; 2],
    driver: Option<&Driver<'_>>,
) -> Option<Vec<String>> {
    let [left, right] = ranges else { return None };
    let (node, post) = match node {
        Node::Filter { input, predicates } => (input.as_ref(), predicates.as_slice()),
        _ => (node, &[][..]),
    };
    let Node::Join {
        outer,
        inner: Inner::Query(plan),
        method:
            JoinMethod::HashPairs {
                keys,
                build_left,
                widths: (w, _),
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
            (JoinOutput::Semi, None, true) => "Hash Right Semi Join",
            (JoinOutput::Anti, None, true) => "Hash Right Anti Join",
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
        let (a, x, i) = input(access, left, outer, driver, next[0], l.0)?;
        let (b, y, j) = input(access, right, &plan.root, None, next[1], r.0)?;
        let (probe, x, build, y) = if *build_left {
            (b, y, a, x)
        } else {
            (a, x, b, y)
        };
        clauses.push(format!("({x} = {y})"));
        scans = Some((probe, build, [i, j]));
    }
    let (probe, build, end) = scans?;
    let start = *next;
    *next = end;
    let mut lines = vec![
        title.into(),
        format!("  Hash Cond: {}", conjunction(&clauses)),
    ];
    if !post.is_empty() {
        let term = |s: usize| {
            if s < *w {
                output_term(access, &ranges[..1], start[0], outer, s)
            } else {
                output_term(access, &ranges[1..], start[1], &plan.root, s - w)
            }
        };
        let tests = post
            .iter()
            .map(|p| predicate(p, &term))
            .collect::<Option<Vec<_>>>()?;
        lines.push(format!("  Filter: {}", conjunction(&tests)));
    }
    child(&mut lines, probe);
    let mut hash = vec!["Hash".into()];
    child(&mut hash, build);
    child(&mut lines, hash);
    Some(lines)
}

/// Number surviving scans in the partition map's order, independently
/// of the order in which overlapping ranges produce join branches.
pub(super) fn ranks(access: &Access<'_>, children: &[Node]) -> Option<Vec<[usize; 2]>> {
    let slot = |mut n: &Node| loop {
        match n {
            Node::Filter { input, .. } | Node::Projection { input, .. } => n = input,
            Node::Scan { table, .. } => {
                let binding = access.binding(table).ok()?;
                let mut leaves = binding.leaves();
                let (i, _) = leaves.next()?;
                return leaves.next().is_none().then_some(i);
            }
            _ => return None,
        }
    };
    let mut result = Vec::new();
    for node in children {
        let n = if let Node::Filter { input, .. } = node {
            input.as_ref()
        } else {
            node
        };
        let Node::Join {
            outer,
            inner: Inner::Query(inner),
            method: JoinMethod::HashPairs { .. },
            ..
        } = n
        else {
            return None;
        };
        result.push([slot(outer)?, slot(&inner.root)?]);
    }
    for i in 0..2 {
        let mut positions = (0..children.len()).collect::<Vec<_>>();
        positions.sort_unstable_by_key(|&j| result[j][i]);
        for (rank, j) in positions.into_iter().enumerate() {
            result[j][i] = rank + 1;
        }
    }
    Some(result)
}
