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

//! Resolve the leaf ordinals of each input independently. A projection
//! restoring SQL order can follow a join of the third input before the second.
use super::*;
use executor::plan::{IndexSearch, ScanAccess};

fn slot(access: &Access<'_>, n: &Node) -> Option<(usize, usize)> {
    let scan = match n {
        Node::Filter { input, .. } => input.as_ref(),
        _ => n,
    };
    let Node::Scan { table, .. } = scan else {
        return None;
    };
    let binding = access.binding(table).ok()?;
    let mut leaves = binding.leaves();
    let (i, _) = leaves.next()?;
    leaves
        .next()
        .is_none()
        .then_some((i, scan_width(&binding.table)))
}

fn edge(
    access: &Access<'_>,
    node: &Node,
    left: Vec<String>,
    driver: &Node,
    a: &Range,
    i: usize,
    b: &Range,
    j: usize,
    width: usize,
) -> Option<Vec<String>> {
    let Node::Join {
        inner: Inner::Query(inner),
        condition: c,
        method,
        ..
    } = node
    else {
        return None;
    };
    if !c.on_probes.is_empty() {
        return None;
    }
    let preserve = match c.output {
        JoinOutput::Matches => false,
        JoinOutput::PreserveLeft { .. } => true,
        _ => return None,
    };
    let target = &inner.root;
    let lhs = |s| Some(leaf(access, a, i, driver, s)?.1);
    let rhs = |s| Some(leaf(access, b, j, target, s)?.1);
    match method {
        JoinMethod::HashPairs {
            keys,
            build_left,
            widths,
        } if !c.lateral && c.predicates.is_empty() && widths.0 == width => {
            let mut terms = Vec::new();
            for (x, y) in keys {
                let (l, r) = (
                    levels::key(access, driver, x.0, lhs(x.0)?)?,
                    levels::key(access, target, y.0, rhs(y.0)?)?,
                );
                terms.push(if *build_left {
                    format!("({r} = {l})")
                } else {
                    format!("({l} = {r})")
                });
            }
            let right = leaf(access, b, j, target, 0)?.0;
            let (probe, build) = if *build_left {
                (right, left)
            } else {
                (left, right)
            };
            let title = if preserve && c.left_nulls == Some(width) {
                "Hash Full Join"
            } else if !preserve {
                "Hash Join"
            } else if *build_left {
                "Hash Right Join"
            } else {
                "Hash Left Join"
            };
            Some(scope::join(
                title,
                Some(format!("  Hash Cond: {}", conjunction(&terms))),
                probe,
                scope::wrap("Hash", build),
            ))
        }
        JoinMethod::NestedLoop { probe: None } => {
            let title = if preserve {
                "Nested Loop Left Join"
            } else {
                "Nested Loop"
            };
            if c.lateral && c.predicates.is_empty() {
                let Node::Scan {
                    table,
                    access:
                        ScanAccess::Secondary {
                            index,
                            key: IndexSearch::OuterTuple { slots, covered },
                        },
                } = target
                else {
                    return None;
                };
                let [s] = slots.as_slice() else { return None };
                let binding = access.binding(table).ok()?;
                let (_, part) = binding.leaves().next()?;
                let idx = part.logical_indexes().find(|t| t.oid == *index)?;
                let name = quote(String::from_utf8(idx.name.to_vec()).ok()?);
                let term = access
                    .resolver()
                    .ok()?
                    .index_definition(*index, 1, true)
                    .ok()??;
                let relation = nested::numbered(b, j).relation(access, table, false)?;
                let method = if *covered {
                    "Index Only Scan"
                } else {
                    "Index Scan"
                };
                let key = lhs(s.0)?;
                let mut lines = vec![
                    format!("{method} using {name} on {relation}"),
                    format!("  Index Cond: ({term} = {key})"),
                ];
                if let InnerReuse::Memoize { slot: first, .. } = c.reuse {
                    if first != *s {
                        return None;
                    }
                    let mut memo = vec![
                        "Memoize".into(),
                        format!("  Cache Key: {key}"),
                        "  Cache Mode: logical".into(),
                    ];
                    child(&mut memo, lines);
                    lines = memo;
                } else if c.reuse != InnerReuse::Scan {
                    return None;
                }
                return Some(scope::join(title, None, left, lines));
            }
            if c.lateral
                || c.predicates.is_empty()
                || !matches!(c.reuse, InnerReuse::Scan | InnerReuse::Materialize)
            {
                return None;
            }
            let key = |s: usize| if s < width { lhs(s) } else { rhs(s - width) };
            let tests = c
                .predicates
                .iter()
                .map(|p| predicate(p, &key))
                .collect::<Option<Vec<_>>>()?;
            let mut right = leaf(access, b, j, target, 0)?.0;
            if c.reuse == InnerReuse::Materialize {
                let mut buffer = vec!["Materialize".into()];
                child(&mut buffer, right);
                right = buffer;
            }
            Some(scope::join(
                title,
                Some(format!("  Join Filter: {}", conjunction(&tests))),
                left,
                right,
            ))
        }
        _ => None,
    }
}

pub(super) fn render(
    access: &Access<'_>,
    ranges: &[Range],
    children: &[Node],
) -> Option<Vec<Vec<String>>> {
    let [a, b, c] = ranges else { return None };
    let mut positions = vec![];
    let mut inputs = vec![];
    for node in children {
        let (node, post) = if let Node::Filter { input, predicates } = node {
            (input.as_ref(), predicates.as_slice())
        } else {
            (node, &[][..])
        };
        let (join, items) = if let Some((n, items)) = singleton::items(node) {
            (n, Some(items))
        } else {
            (node, None)
        };
        let Node::Join {
            outer,
            inner: Inner::Query(third),
            ..
        } = join
        else {
            return None;
        };
        let Node::Join {
            outer: driver,
            inner: Inner::Query(second),
            ..
        } = outer.as_ref()
        else {
            return None;
        };
        if post.is_empty() && !matches!(driver.as_ref(), Node::Filter { .. }) {
            return None;
        }
        let (i, x) = slot(access, driver)?;
        let (j, y) = slot(access, &second.root)?;
        let (k, z) = slot(access, &third.root)?;
        if let Some(items) = items {
            if items.len() != x + y + z
                || !items
                    .iter()
                    .zip((0..x).chain(x + y..x + y + z).chain(x..x + y))
                    .all(|(item, s)| matches!(item,ProjectionItem::Forward(v) if v.0==s))
            {
                return None;
            }
        }
        positions.push([i, j, k]);
        inputs.push((join, outer, driver, x, y, items.is_some(), post));
    }
    for s in 0..3 {
        let mut order = (0..children.len()).collect::<Vec<_>>();
        order.sort_unstable_by_key(|&n| positions[n][s]);
        for (rank, n) in order.into_iter().enumerate() {
            positions[n][s] = rank + 1
        }
    }
    inputs
        .into_iter()
        .zip(positions)
        .map(|((join, outer, driver, x, y, swap, post), [i, j, k])| {
            let (middle, last) = if swap { (c, b) } else { (b, c) };
            let base = leaf(access, a, i, driver, 0)?.0;
            let prefix = edge(access, outer, base, driver, a, i, middle, j, x)?;
            let mut lines = edge(access, join, prefix, driver, a, i, last, k, x + y)?;
            if !post.is_empty() {
                let term = |s| {
                    if s < x {
                        Some(leaf(access, a, i, driver, s)?.1)
                    } else {
                        None
                    }
                };
                let tests = post
                    .iter()
                    .map(|p| predicate(p, &term))
                    .collect::<Option<Vec<_>>>()?;
                lines.insert(2, format!("  Filter: {}", conjunction(&tests)));
            }
            Some(lines)
        })
        .collect()
}

pub(super) fn small(
    access: &Access<'_>,
    ranges: &[Range],
    node: &Node,
    n: usize,
) -> Option<Vec<String>> {
    let [a, b] = ranges else { return None };
    let Node::Join {
        outer,
        method: JoinMethod::NestedLoop { probe: None },
        condition: c,
        ..
    } = node
    else {
        return None;
    };
    if c.lateral
        || !matches!(
            c.output,
            JoinOutput::Matches | JoinOutput::PreserveLeft { .. }
        )
    {
        return None;
    }
    let (_, width) = slot(access, outer)?;
    edge(
        access,
        node,
        leaf(access, a, n, outer, 0)?.0,
        outer,
        a,
        n,
        b,
        n,
        width,
    )
}

/// Binary merge nodes with the same pathkeys form one ordered stream.
pub(super) fn limited(access: &Access<'_>, ranges: &[Range], node: &Node) -> Option<Vec<String>> {
    let [a, b] = ranges else { return None };
    let mut joins = Vec::new();
    let mut lines = match node {
        Node::Append { children } => {
            joins.extend(children);
            vec!["Append".into()]
        }
        Node::MergeAppend { keys, .. } => {
            let [key] = keys.as_slice() else { return None };
            let mut stack = vec![node];
            while let Some(n) = stack.pop() {
                if let Node::MergeAppend {
                    children,
                    keys: other,
                    ..
                } = n
                {
                    if !matches!(other.as_slice(), [k] if k.slot == key.slot && k.descending == key.descending &&
                        k.nulls_first == key.nulls_first && k.comparison == key.comparison)
                    {
                        return None;
                    }
                    stack.extend(children.iter().rev());
                } else {
                    joins.push(n)
                }
            }
            let Node::Join { outer, .. } = *joins.first()? else {
                return None;
            };
            let direction = if key.descending { " DESC" } else { "" };
            let col = ordered::input_name(access, outer, key.slot.0)?;
            vec![
                "Merge Append".into(),
                format!("  Sort Key: {}.{col}{direction}", quote(a.alias.clone())),
            ]
        }
        _ => return None,
    };
    for (i, join) in joins.into_iter().enumerate() {
        let Node::Join { outer, .. } = join else {
            return None;
        };
        let (_, width) = slot(access, outer)?;
        let n = i + 1;
        let outer_scan = leaf(access, a, n, outer, 0)?.0;
        child(
            &mut lines,
            edge(access, join, outer_scan, outer, a, n, b, n, width)?,
        );
    }
    Some(lines)
}
