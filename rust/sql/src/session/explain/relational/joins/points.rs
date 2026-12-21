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

//! Read point bounds and residual equalities from a physical left-join
//! chain. Join association may have changed, but range order is stable.
use super::super::quote;
use super::{child, ordered, Access, Inner, JoinMethod, JoinOutput, Node, Range, Tree};
use executor::plan::{HeapFetch, IndexSearch, ScanAccess};

pub(super) fn ranges<'a>(tree: &'a Tree, out: &mut Vec<&'a Range>) -> Option<()> {
    match tree {
        Tree::Scan(range) => out.push(range),
        Tree::Join { left, right, .. } => {
            ranges(left, out)?;
            ranges(right, out)?;
        }
        _ => return None,
    }
    Some(())
}

struct Path {
    first: String,
    last: String,
    lines: Vec<String>,
}

fn scan(access: &Access<'_>, range: &Range, node: &Node) -> Option<Path> {
    let Node::Scan {
        table,
        access:
            ScanAccess::Secondary {
                index,
                key: IndexSearch::Tuple(search),
            },
    } = node
    else {
        return None;
    };
    if !matches!(
        search.heap,
        Some(HeapFetch::Member {
            position: 0,
            covered: true
        })
    ) || search.comparison != scalar::Comparison::Eq
    {
        return None;
    }
    let [bound] = search.bound.as_slice() else {
        return None;
    };
    let value = bound.as_i64().ok()??;
    let binding = access.binding(table).ok()?;
    let column = binding.table.index_target(*index).ok()?.column;
    let slot = binding
        .table
        .codec()
        .columns()
        .iter()
        .position(|c| c.id == column)?;
    let name = ordered::input_name(access, node, slot)?;
    let first = format!("{}.{name}", quote(range.alias.clone()));
    let lines = vec![
        range.scan_path(access, node, false, true)?,
        format!("  Index Cond: ({name} = {value})"),
    ];
    Some(Path {
        last: first.clone(),
        first,
        lines,
    })
}

pub(super) fn bound(access: &Access<'_>, range: &Range, node: &Node) -> Option<Vec<String>> {
    Some(scan(access, range, node)?.lines)
}

fn chain(
    access: &Access<'_>,
    ranges: &mut std::slice::Iter<'_, &Range>,
    node: &Node,
) -> Option<Path> {
    let Node::Join {
        outer,
        inner: Inner::Query(plan),
        method,
        condition,
    } = node
    else {
        return scan(access, ranges.next()?, node);
    };
    if !matches!(
        condition.output,
        JoinOutput::PreserveLeft { .. } | JoinOutput::Matches
    ) || condition.left_nulls.is_some()
        || condition.lateral
        || !condition.on_probes.is_empty()
    {
        return None;
    }
    match method {
        JoinMethod::NestedLoop { probe: None } if condition.predicates.len() <= 1 => {
            let left = chain(access, ranges, outer)?;
            let right = scan(access, ranges.next()?, &plan.root)?;
            let name = if condition.output == JoinOutput::Matches {
                "Nested Loop"
            } else {
                "Nested Loop Left Join"
            };
            let mut lines = vec![name.into()];
            if !condition.predicates.is_empty() {
                lines.push(format!("  Join Filter: ({} = {})", left.last, right.first));
            }
            child(&mut lines, left.lines);
            child(&mut lines, right.lines);
            Some(Path {
                first: left.first,
                last: right.last,
                lines,
            })
        }
        JoinMethod::Hash { outer: slots, .. } if condition.predicates.len() == 1 => {
            let [slot] = slots.as_slice() else {
                return None;
            };
            let range = ranges.next()?;
            let field = ordered::input_name(access, outer, slot.0)?;
            let first = format!("{}.{field}", quote(range.alias.clone()));
            let right = chain(access, ranges, &plan.root)?;
            let mut lines = vec![
                "Hash Left Join".into(),
                format!("  Hash Cond: ({first} = {})", right.first),
            ];
            child(&mut lines, vec![range.path(access, outer, false)?]);
            let mut hash = vec!["Hash".into()];
            child(&mut hash, right.lines);
            child(&mut lines, hash);
            Some(Path {
                first,
                last: right.last,
                lines,
            })
        }
        _ => None,
    }
}

pub(super) fn right_bound(q: &super::Query<'_>) -> bool {
    use super::{ColumnRef, Expr, JoinKind, Source};
    if !matches!(
        q.sources.single_root(),
        Some(Source::Join {
            kind: JoinKind::Full,
            ..
        })
    ) {
        return false;
    }
    let [query::Predicate::Compare { left, right, .. }] = q.filter.as_slice() else {
        return false;
    };
    matches!((left,right),(Expr::Column(ColumnRef::Column(v)), Expr::SignedInteger{..}) | (Expr::SignedInteger{..},Expr::Column(ColumnRef::Column(v))) if v.relation.0==1)
}

pub(super) fn render(
    access: &Access<'_>,
    tree: &Tree,
    node: &Node,
    reverse: bool,
) -> Option<Vec<String>> {
    if !matches!(
        node,
        Node::Join {
            inner: Inner::Query(_),
            ..
        }
    ) {
        return None;
    }
    let mut entries = Vec::new();
    ranges(tree, &mut entries)?;
    if reverse && entries.len() == 2 {
        entries.reverse();
    }
    let mut entries = entries.iter();
    let path = chain(access, &mut entries, node)?;
    entries.next().is_none().then_some(path.lines)
}
