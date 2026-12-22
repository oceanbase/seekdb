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

//! Display local and final grouping with each child's USING aliases.
use super::*;
use executor::plan::SortKey;
pub(super) mod local;

pub(super) fn collect<'a>(node: &'a Node, out: &mut Vec<&'a Node>) {
    if let Node::MergeAppend { children, .. } = node {
        for child in children.iter() {
            collect(child, out);
        }
    } else {
        out.push(node);
    }
}

fn sorted(
    access: &Access<'_>,
    range: &Range,
    number: usize,
    node: &Node,
    slots: &[usize],
    names: &[String],
) -> Option<(Vec<String>, Vec<String>)> {
    let Node::Sort { input, keys, .. } = node else {
        return None;
    };
    if keys.len() != slots.len()
        || !keys
            .iter()
            .zip(slots)
            .all(|(k, s)| k.slot.0 == *s && !k.descending && !k.nulls_first)
    {
        return None;
    }
    let (scan, _) = leaf(access, range, number, input, *slots.first()?)?;
    let alias = quote(if number == 0 {
        range.alias.clone()
    } else {
        format!("{}_{number}", range.alias)
    });
    let terms = names
        .iter()
        .map(|name| format!("{alias}.{name}"))
        .collect::<Vec<_>>();
    let mut lines = vec!["Sort".into(), format!("  Sort Key: {}", terms.join(", "))];
    child(&mut lines, scan);
    Some((lines, terms))
}

fn group(keys: &[SortKey], terms: &[String], input: Vec<String>) -> Option<Vec<String>> {
    let mut lines = vec![
        "Group".into(),
        format!("  Group Key: {}", ordered::Labels::keys(terms, keys)?),
    ];
    child(&mut lines, input);
    Some(lines)
}

fn branch(
    access: &Access<'_>,
    ranges: &[Range],
    names: &[String],
    number: usize,
    node: &Node,
) -> Option<(Vec<String>, Vec<String>)> {
    let [l, r] = ranges else { return None };
    let Node::Aggregate {
        hashed: false,
        input,
        keys,
        ..
    } = node
    else {
        return None;
    };
    let Node::Sort {
        input, keys: order, ..
    } = input.as_ref()
    else {
        return None;
    };
    let (input, items) = singleton::items(input)?;
    let (input, filters) = match input {
        Node::Filter { input, predicates } => (input.as_ref(), predicates.as_slice()),
        node => (node, &[][..]),
    };
    let Node::Join {
        outer,
        inner: Inner::Query(inner),
        method: JoinMethod::Merge { keys: pairs },
        condition,
    } = input
    else {
        return None;
    };
    let width = condition.left_nulls?;
    if !matches!(condition.output, JoinOutput::PreserveLeft { .. })
        || names.len() != pairs.len()
        || items.len() != pairs.len()
    {
        return None;
    }
    let (a, b): (Vec<_>, Vec<_>) = pairs.iter().map(|(a, b)| (a.0, b.0)).unzip();
    let (left, lt) = sorted(access, l, number, outer, &a, names)?;
    let (right, rt) = sorted(access, r, number, &inner.root, &b, names)?;
    let term = |slot: usize| {
        if slot < width {
            lt.get(a.iter().position(|&s| s == slot)?).cloned()
        } else {
            rt.get(b.iter().position(|&s| s == slot - width)?).cloned()
        }
    };
    let mut lines = vec!["Merge Full Join".into()];
    let tests = condition
        .predicates
        .iter()
        .map(|p| predicate(p, &term))
        .collect::<Option<Vec<_>>>()?;
    lines.push(format!("  Merge Cond: {}", conjunction(&tests)));
    if !filters.is_empty() {
        let labels = filters
            .iter()
            .map(|p| predicate(p, &term))
            .collect::<Option<Vec<_>>>()?;
        lines.push(format!("  Filter: {}", conjunction(&labels)));
    }
    child(&mut lines, left);
    child(&mut lines, right);
    let terms = items
        .iter()
        .map(|item| {
            let ProjectionItem::Compute { expr, .. } = item else {
                return None;
            };
            Some(format!("({})", predicate(expr, &term)?))
        })
        .collect::<Option<Vec<_>>>()?;
    let mut sort = vec![
        "Sort".into(),
        format!("  Sort Key: {}", ordered::Labels::keys(&terms, order)?),
    ];
    child(&mut sort, lines);
    Some((group(keys, &terms, sort)?, terms))
}

pub(super) fn render(
    access: &Access<'_>,
    ranges: &[Range],
    names: &[String],
    root: &Node,
) -> Option<Vec<String>> {
    let Node::Aggregate {
        hashed: false,
        input,
        keys,
        ..
    } = root
    else {
        return None;
    };
    let Node::MergeAppend { keys: order, .. } = input.as_ref() else {
        return None;
    };
    let mut nodes = vec![];
    collect(input, &mut nodes);
    let mut merge = vec!["Merge Append".into()];
    let mut terms = vec![];
    for (number, node) in nodes.into_iter().enumerate() {
        let (local, labels) = branch(access, ranges, names, number, node)?;
        if number == 0 {
            merge.push(format!(
                "  Sort Key: {}",
                ordered::Labels::keys(&labels, order)?
            ));
            terms = labels;
        }
        child(&mut merge, local);
    }
    group(keys, &terms, merge)
}

/// Resolve the surviving grouping slots against parent ranges. The
/// children carry numbered aliases but the final sort is above Append.
pub(super) fn joined(access: &Access<'_>, ranges: &[Range], root: &Node) -> Option<Vec<String>> {
    let Node::Aggregate {
        input,
        keys,
        hashed: false,
        sets,
        ..
    } = root
    else {
        return None;
    };
    let Node::Sort {
        input,
        keys: order,
        presorted: 0,
        ..
    } = input.as_ref()
    else {
        return None;
    };
    let (Node::Append { children }, items) = singleton::items(input)? else {
        return None;
    };
    if keys.is_empty() || !sets.is_empty() || ranges.len() < 2 {
        return None;
    }
    let first = project(children.first()?);
    let mut names = vec![String::new(); items.len()];
    for key in keys.iter().chain(order) {
        let ProjectionItem::Forward(i) = items.get(key.slot.0)? else {
            return None;
        };
        names[key.slot.0] = prefix_key(access, ranges, 0, first, i.0)?;
    }
    let mut lines = vec![
        "GroupAggregate".into(),
        format!("  Group Key: {}", ordered::Labels::keys(&names, keys)?),
    ];
    let mut sort = vec![
        "Sort".into(),
        format!("  Sort Key: {}", ordered::Labels::keys(&names, order)?),
    ];
    let mut append = vec!["Append".into()];
    for (i, node) in children.iter().enumerate() {
        child(&mut append, subtree(access, ranges, i + 1, node)?)
    }
    child(&mut sort, append);
    child(&mut lines, sort);
    Some(lines)
}

pub(super) fn hashed(access: &Access<'_>, ranges: &[Range], root: &Node) -> Option<Vec<String>> {
    let Node::Sort {
        input,
        keys: order,
        presorted: 0,
        ..
    } = root
    else {
        return None;
    };
    let Node::Aggregate {
        input,
        expressions,
        keys,
        sets,
        hashed: true,
        ..
    } = input.as_ref()
    else {
        return None;
    };
    if !sets.is_empty() || keys.is_empty() {
        return None;
    }
    let (Node::Append { children }, items) = singleton::items(input)? else {
        return None;
    };
    let mut names = vec![String::new(); items.len()];
    let mut outputs = vec![String::new(); expressions.len()];
    let first = children.first()?;
    for key in keys {
        let ProjectionItem::Forward(slot) = items.get(key.slot.0)? else {
            return None;
        };
        names[key.slot.0] = prefix_key(access, ranges, 0, first, slot.0)?;
    }
    for s in order {
        let executor::plan::AggregateExpr::GroupKey(k) = expressions.get(s.slot.0)? else {
            return None;
        };
        let label = names.get(k.0)?;
        if label.is_empty() {
            return None;
        }
        outputs[s.slot.0] = label.clone();
    }
    let mut sort = vec![
        "Sort".into(),
        format!("  Sort Key: {}", ordered::Labels::keys(&outputs, order)?),
    ];
    let mut group = vec![
        "HashAggregate".into(),
        format!("  Group Key: {}", ordered::Labels::keys(&names, keys)?),
    ];
    let mut append = vec!["Append".into()];
    for (i, node) in children.iter().enumerate() {
        child(&mut append, subtree(access, ranges, i + 1, node)?)
    }
    child(&mut group, append);
    child(&mut sort, group);
    Some(sort)
}
