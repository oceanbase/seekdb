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

//! Explain an ordered product from the actual sequence of leaf joins.
use super::*;
use executor::plan::{IndexSearch, ScanAccess};

pub(super) fn calculation(
    e: &scalar::PhysicalExpr,
    term: &impl Fn(usize) -> Option<String>,
) -> Option<String> {
    if let Kind::Constant(v) = e.kind() {
        if e.result_type().oid() == sql_types::Oid::TEXT {
            let value = std::str::from_utf8(v.as_bytes().ok()??).ok()?;
            return Some(format!("'{}'::text", value.replace('\'', "''")));
        }
    }
    let Kind::Call {
        function,
        arguments,
        ..
    } = e.kind()
    else {
        return predicate(e, term);
    };
    let Some(op) = sql_types::postgres::builtins::OPERATORS
        .iter()
        .find(|op| op.procedure.oid == function.oid())
    else {
        let proc = sql_types::postgres::builtins::procedure::signature(function.oid())?;
        let args = arguments
            .iter()
            .enumerate()
            .map(|(i, v)| {
                if let Kind::Constant(value) = v.kind() {
                    if v.result_type().oid() == sql_types::Oid::VARCHAR
                        && proc.args.get(i) == Some(&sql_types::Oid::TEXT)
                    {
                        let s = std::str::from_utf8(value.as_bytes().ok()??).ok()?;
                        return Some(format!("'{}'::text", s.replace('\'', "''")));
                    }
                }
                calculation(v, term)
            })
            .collect::<Option<Vec<_>>>()?;
        return Some(format!(
            "{}({})",
            quote(proc.name.to_owned()),
            args.join(", ")
        ));
    };
    let [a, b] = arguments.as_ref() else {
        return None;
    };
    let op = op.name.symbol();
    Some(format!(
        "({} {op} {})",
        calculation(a, term)?,
        calculation(b, term)?
    ))
}

fn branch(
    access: &Access<'_>,
    left: &Range,
    right: &Range,
    n: usize,
    node: &Node,
) -> Option<(Vec<String>, String)> {
    let (local, targets) = singleton::items(node)?;
    let [ProjectionItem::Compute { expr, .. }] = targets else {
        return None;
    };
    let Node::Filter { input, predicates } = local else {
        return None;
    };
    let [filter] = predicates.as_slice() else {
        return None;
    };
    let (join, items) = singleton::items(input)?;
    let l = nested::numbered(left, n);
    let r = nested::numbered(right, n);
    let (base, other, mut lines, first, second) = match project(join) {
        Node::Join {
            outer,
            inner: Inner::Query(inner),
            method: JoinMethod::Merge { keys },
            ..
        } => {
            let [(a, b)] = keys.as_slice() else {
                return None;
            };
            let Node::Scan { table, .. } = outer.as_ref() else {
                return None;
            };
            let x = ordered::input_name(access, outer, a.0)?;
            let y = ordered::input_name(access, &inner.root, b.0)?;
            let condition = format!(
                "  Merge Cond: ({}.{x} = {}.{y})",
                quote(l.alias.clone()),
                quote(r.alias.clone())
            );
            (
                table,
                &inner.root,
                vec!["Merge Join".into(), condition],
                vec![l.path(access, outer, false)?],
                vec![r.path(access, &inner.root, false)?],
            )
        }
        Node::IndexNestedLoopJoin(j) => {
            let binding = access.binding(&j.inner.table).ok()?;
            let (_, leaf) = binding.leaves().next()?;
            let index = leaf.logical_indexes().find(|idx| idx.oid == j.inner.index)?;
            let name = quote(String::from_utf8(index.name.to_vec()).ok()?);
            let relation = l.relation(access, &j.inner.table, false)?;
            let key = access
                .resolver()
                .ok()?
                .index_definition(index.oid, 1, true)
                .ok()??;
            let value = ordered::input_name(access, &j.outer, j.outer_slot.0)?;
            let path = vec![
                format!("Index Scan using {name} on {relation}"),
                format!("  Index Cond: ({key} = {}.{value})", quote(r.alias.clone())),
            ];
            (
                &j.inner.table,
                j.outer.as_ref(),
                vec!["Nested Loop".into()],
                vec![r.path(access, &j.outer, false)?],
                path,
            )
        }
        _ => return None,
    };
    let table = access.resolve(base).ok()?;
    let width = scan_width(&table);
    let term = |slot: usize, local: bool| {
        let field = |id: usize| {
            let (range, col) = if id < width {
                (
                    if local { &l } else { left },
                    quote(String::from_utf8(table.codec().columns().get(id)?.name.clone()).ok()?),
                )
            } else {
                (
                    if local { &r } else { right },
                    ordered::input_name(access, other, id - width)?,
                )
            };
            Some(format!("{}.{}", quote(range.alias.clone()), col))
        };
        match items.get(slot)? {
            ProjectionItem::Forward(id) => field(id.0),
            ProjectionItem::Compute { expr, .. } => probe::term(expr, &field),
            _ => None,
        }
    };
    lines.push(format!(
        "  Join Filter: {}",
        calculation(filter, &|s| term(s, true))?
    ));
    child(&mut lines, first);
    child(&mut lines, second);
    Some((lines, calculation(expr, &|s| term(s, false))?))
}

pub(super) fn render(access: &Access<'_>, ranges: &[Range], root: &Node) -> Option<Vec<String>> {
    let [driver, l, r] = ranges else { return None };
    let (outer, inner, c) = singleton::nested(root)?;
    if c.lateral
        || c.reuse != InnerReuse::Materialize
        || !c.predicates.is_empty()
        || c.output != JoinOutput::Matches
    {
        return None;
    }
    let Node::MergeAppend { keys, .. } = outer else {
        return None;
    };
    let Node::Scan {
        access:
            ScanAccess::Secondary {
                index,
                key: IndexSearch::Tuple(search),
            },
        ..
    } = inner
    else {
        return None;
    };
    let [value] = search.bound.as_slice() else {
        return None;
    };
    let key = access
        .resolver()
        .ok()?
        .index_definition(*index, 1, true)
        .ok()??;
    let scan = vec![
        driver.scan_path(access, inner, false, true)?,
        format!("  Index Cond: ({key} = {})", value.as_i64().ok()??),
    ];
    let mut children = vec![];
    grouped::collect(outer, &mut children);
    let mut append = vec!["Merge Append".into()];
    for (i, node) in children.into_iter().enumerate() {
        let (lines, term) = branch(access, l, r, i + 1, node)?;
        if i == 0 {
            append.push(format!(
                "  Sort Key: {}",
                ordered::Labels::keys(&[format!("({term})")], keys)?
            ))
        }
        child(&mut append, lines);
    }
    let mut result = vec!["Nested Loop".into()];
    child(&mut result, append);
    child(&mut result, scope::wrap("Materialize", scan));
    Some(result)
}
