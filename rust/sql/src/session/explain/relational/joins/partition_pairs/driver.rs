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

//! A unique set of matching values drives a partitioned index scan.
//! Reserve aliases for all parents before numbering the leaf scans.
use super::*;
use crate::rows::BindingId;
use executor::plan::IndexNestedLoopJoin;

pub(super) fn ranges(q: &Query<'_>) -> Option<Vec<Range>> {
    let [first] = q.relations.as_slice() else {
        return None;
    };
    let [sub] = q.subqueries.as_slice() else {
        return None;
    };
    let (b, c) = match sub.relations.as_slice() {
        [b, c] if sub.subqueries.is_empty() => (b, c),
        [b] => {
            let [last] = sub.subqueries.as_slice() else {
                return None;
            };
            let [c] = last.relations.as_slice() else {
                return None;
            };
            (b, c)
        }
        _ => return None,
    };
    [first, b, c].into_iter().map(Range::new).collect()
}

fn indexed(
    access: &Access<'_>,
    range: &Range,
    j: &IndexNestedLoopJoin<BindingId, catalog::Oid>,
    value: &str,
) -> Option<Vec<String>> {
    let binding = access.binding(&j.inner.table).ok()?;
    let (_, leaf) = binding.leaves().next()?;
    let index = leaf.logical_indexes().find(|i| i.oid == j.inner.index)?;
    let key = access
        .resolver()
        .ok()?
        .index_definition(index.oid, 1, true)
        .ok()??;
    let relation = range.relation(access, &j.inner.table, false)?;
    let name = quote(String::from_utf8(index.name.to_vec()).ok()?);
    Some(vec![
        format!("Index Scan using {name} on {relation}"),
        format!("  Index Cond: ({key} = {value})"),
    ])
}

fn column(access: &Access<'_>, table: &BindingId, slot: usize) -> Option<String> {
    let binding = access.binding(table).ok()?;
    let field = binding.table.codec().columns().get(slot)?;
    Some(quote(String::from_utf8(field.name.clone()).ok()?))
}

fn source(
    access: &Access<'_>,
    ranges: &[Range],
    node: &Node,
    fields: &[ProjectionItem],
) -> Option<(Vec<String>, Vec<String>)> {
    let [b, c] = ranges else { return None };
    let ProjectionItem::Forward(key) = fields.first()? else {
        return None;
    };
    if let Node::Join {
        outer,
        inner: Inner::Query(inner),
        method,
        condition,
        ..
    } = node
    {
        let value = leaf(access, b, 0, outer, key.0)?.1;
        let lines = subtree(access, ranges, 0, node)?;
        match (fields, method, condition.output) {
            ([_], JoinMethod::Hash { .. }, JoinOutput::Semi) => return Some((lines, vec![value])),
            (
                [_, ProjectionItem::Forward(rhs)],
                JoinMethod::HashPairs { widths, .. },
                JoinOutput::Matches,
            ) => {
                let other = leaf(access, c, 0, &inner.root, rhs.0.checked_sub(widths.0)?)?.1;
                return Some((lines, vec![value, other]));
            }
            _ => return None,
        }
    }
    let (Node::IndexNestedLoopJoin(j), items) = singleton::items(node)? else {
        return None;
    };
    let [_, ProjectionItem::Forward(rhs)] = fields else {
        return None;
    };
    let ProjectionItem::Compute { expr, .. } = items.get(rhs.0)? else {
        return None;
    };
    let (_, inputs) = singleton::items(&j.outer)?;
    let (outer, value) = leaf(access, b, 0, &j.outer, j.outer_slot.0)?;
    let other = ordered_key::calculation(expr, &|s| {
        Some(format!(
            "{}.{}",
            quote(c.alias.clone()),
            column(access, &j.inner.table, s.checked_sub(inputs.len())?)?
        ))
    })?;
    let mut lines = vec!["Nested Loop".into()];
    child(&mut lines, outer);
    child(&mut lines, indexed(access, c, j, &value)?);
    Some((lines, vec![value, other]))
}

fn branch(
    access: &Access<'_>,
    ranges: &[Range],
    node: &Node,
    order: usize,
) -> Option<(Vec<String>, String)> {
    let (target, inputs) = ranges.split_first()?;
    if let Node::Join {
        outer,
        method: JoinMethod::Merge { .. },
        condition,
        ..
    } = node
    {
        if condition.output != JoinOutput::Semi {
            return None;
        }
        let Node::Sort { input, .. } = outer.as_ref() else {
            return None;
        };
        return Some((
            merge::semi(access, ranges, node, order)?,
            ordered::input_name(access, input, order)?,
        ));
    }
    let Node::IndexNestedLoopJoin(j) = project(node) else {
        return None;
    };
    let Node::Distinct { input, keys, .. } = j.outer.as_ref() else {
        return None;
    };
    let Node::Sort {
        input, keys: sort, ..
    } = input.as_ref()
    else {
        return None;
    };
    let (base, fields) = singleton::items(input)?;
    let (lines, values) = source(access, inputs, base, fields)?;
    let [group] = keys.as_slice() else {
        return None;
    };
    let [sort] = sort.as_slice() else { return None };
    if sort.slot != group.slot || sort.descending || sort.nulls_first {
        return None;
    }
    let mut ordered = vec![
        "Sort".into(),
        format!("  Sort Key: {}", values.get(sort.slot.0)?),
    ];
    child(&mut ordered, lines);
    let mut unique = vec!["Unique".into()];
    child(&mut unique, ordered);
    let mut lookup = indexed(access, target, j, values.get(j.outer_slot.0)?)?;
    let field = |s: usize| column(access, &j.inner.table, s.checked_sub(values.len())?);
    let mut filters = vec![];
    let mut on = vec![];
    for p in &j.condition.predicates {
        if let Some(local) = predicate(p, &field) {
            filters.push(local);
        } else {
            on.push(predicate(p, &|s| {
                if s < values.len() {
                    Some(values[s].clone())
                } else {
                    Some(format!("{}.{}", quote(target.alias.clone()), field(s)?))
                }
            })?);
        }
    }
    let mut lines = vec!["Nested Loop".into()];
    if !on.is_empty() {
        lines.push(format!("  Join Filter: {}", conjunction(&on)))
    }
    if !filters.is_empty() {
        lookup.push(format!("  Filter: {}", conjunction(&filters)))
    }
    child(&mut lines, unique);
    child(&mut lines, lookup);
    Some((lines, column(access, &j.inner.table, order)?))
}

pub(super) fn render(access: &Access<'_>, ranges: &[Range], node: &Node) -> Option<Vec<String>> {
    let Node::MergeAppend { keys, .. } = node else {
        return None;
    };
    let [key] = keys.as_slice() else { return None };
    if ranges.len() != 3 || key.descending || key.nulls_first {
        return None;
    }
    let mut leaves = vec![];
    grouped::collect(node, &mut leaves);
    let mut used = std::collections::HashSet::new();
    let mut reserve = |r: &Range| {
        if used.insert(r.alias.clone()) {
            return Range {
                schema: r.schema.clone(),
                alias: r.alias.clone(),
            };
        }
        let mut i = 1;
        while !used.insert(format!("{}_{i}", r.alias)) {
            i += 1;
        }
        nested::numbered(r, i)
    };
    let parents = ranges.iter().map(&mut reserve).collect::<Vec<_>>();
    let mut branches = (0..leaves.len()).map(|_| vec![]).collect::<Vec<_>>();
    for r in ranges {
        for group in &mut branches {
            group.push(reserve(r))
        }
    }
    let mut lines = vec!["Merge Append".into()];
    for (node, labels) in leaves.into_iter().zip(branches) {
        let (local, field) = branch(access, &labels, node, key.slot.0)?;
        if lines.len() == 1 {
            lines.push(format!(
                "  Sort Key: {}.{field}",
                quote(parents[0].alias.clone())
            ))
        }
        child(&mut lines, local);
    }
    Some(lines)
}
