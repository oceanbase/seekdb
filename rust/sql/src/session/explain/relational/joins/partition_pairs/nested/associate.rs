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

//! Trace computed columns across a hash join feeding a point lookup.
use super::*;

pub(in super::super) fn render(
    access: &Access<'_>,
    ranges: &[Range],
    number: usize,
    node: &Node,
) -> Option<Vec<String>> {
    let [target, base, driver] = ranges else {
        return None;
    };
    let Node::Filter { input, predicates } = node else {
        return None;
    };
    let [_, test] = predicates.as_slice() else {
        return None;
    };
    let (lookup, items) = singleton::items(input)?;
    let Node::IndexNestedLoopJoin(j) = lookup else {
        return None;
    };
    let [link, guard] = j.condition.predicates.as_slice() else {
        return None;
    };
    let Kind::IsNotNull(checked) = guard.kind() else {
        return None;
    };
    let Node::Join {
        outer,
        inner: Inner::Query(inner),
        method:
            JoinMethod::HashPairs {
                keys,
                widths: (w, y),
                build_left: false,
            },
        condition,
    } = j.outer.as_ref()
    else {
        return None;
    };
    let [(a, b)] = keys.as_slice() else {
        return None;
    };
    if *a != j.outer_slot
        || condition.output != JoinOutput::Matches
        || j.condition.output != JoinOutput::Matches
    {
        return None;
    }
    let (left, key) = leaf(access, target, number, outer, a.0)?;
    let (right, value) = leaf(access, driver, number, &inner.root, b.0)?;
    let mut hash = vec![
        "Hash Join".into(),
        format!("  Hash Cond: ({key} = {value})"),
    ];
    child(&mut hash, left);
    child(&mut hash, scope::wrap("Hash", right));
    let base = numbered(base, number);
    let driver = numbered(driver, number);
    let target = numbered(target, number);
    let binding = access.binding(&j.inner.table).ok()?;
    let (_, leaf) = binding.leaves().next()?;
    let idx = leaf.logical_indexes().find(|i| i.oid == j.inner.index)?;
    let name = quote(String::from_utf8(idx.name.to_vec()).ok()?);
    let relation = base.relation(access, &j.inner.table, false)?;
    let index_col = access
        .resolver()
        .ok()?
        .index_definition(idx.oid, 1, true)
        .ok()??;
    let field = |slot: usize| {
        Some(quote(
            String::from_utf8(
                binding
                    .table
                    .codec()
                    .columns()
                    .get(slot.checked_sub(w + y)?)?
                    .name
                    .clone(),
            )
            .ok()?,
        ))
    };
    let check = field(checked.input_slot()?.0)?;
    let scan = vec![
        format!("Index Scan using {name} on {relation}"),
        format!("  Index Cond: (({index_col} = {key}) AND ({check} IS NOT NULL))"),
    ];
    let column = |slot: usize| {
        let (range, col) = if slot < *w {
            (&target, ordered::input_name(access, outer, slot)?)
        } else if slot < w + y {
            (&driver, ordered::input_name(access, &inner.root, slot - w)?)
        } else {
            (&base, field(slot)?)
        };
        Some(format!("{}.{}", quote(range.alias.clone()), col))
    };
    let link = predicate(link, &column)?;
    let Kind::Call {
        function,
        arguments,
        ..
    } = test.kind()
    else {
        return None;
    };
    if function.comparison() != Some(query::Comparison::Eq) {
        return None;
    }
    let [l, r] = arguments.as_ref() else {
        return None;
    };
    let label = |e: &scalar::PhysicalExpr| {
        let term = match items.get(e.input_slot()?.0)? {
            ProjectionItem::Forward(s) => column(s.0)?,
            ProjectionItem::Compute { expr, .. } => probe::term(expr, &column)?,
            _ => return None,
        };
        match e.result_type().builtin() {
            Some(Oid::VARCHAR) => Some(format!("({term})::text")),
            Some(Oid::TEXT) => Some(term),
            _ => None,
        }
    };
    let mut lines = vec![
        "Nested Loop".into(),
        format!(
            "  Join Filter: ({link} AND ({} = {}))",
            label(l)?,
            label(r)?
        ),
    ];
    child(&mut lines, hash);
    child(&mut lines, scan);
    Some(lines)
}
