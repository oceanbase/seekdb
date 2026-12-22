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

//! Follow aggregate state slots from the final grouping to the individual
//! joined leaves. Child numbering begins at the first visible scan.
use super::*;
use executor::plan::AggregateExpr as Agg;

fn wrap(name: &str, key: String, input: Vec<String>) -> Vec<String> {
    let kind = if name == "Sort" || name == "Merge Append" {
        "Sort"
    } else {
        "Group"
    };
    let mut lines = vec![name.to_owned(), format!("  {kind} Key: {key}")];
    child(&mut lines, input);
    lines
}

fn local(
    access: &Access<'_>,
    ranges: &[Range],
    n: usize,
    node: &Node,
) -> Option<(String, Vec<String>)> {
    let Node::Aggregate {
        hashed,
        input,
        keys,
        expressions,
        sets,
        ..
    } = node
    else {
        return None;
    };
    if !sets.is_empty() || expressions.len() < 2 {
        return None;
    }
    let [key] = keys.as_slice() else { return None };
    let input = match input.as_ref() {
        Node::Sort { input, .. } if !*hashed => input.as_ref(),
        other if *hashed => other,
        _ => return None,
    };
    let (join, items) = singleton::items(input)?;
    let ProjectionItem::Forward(slot) = items.get(key.slot.0)? else {
        return None;
    };
    let name = prefix_key(access, ranges, n, join, slot.0)?;
    let mut rows = subtree(access, ranges, n, join)?;
    if !hashed {
        rows = wrap("Sort", name.clone(), rows)
    }
    let partial = expressions
        .iter()
        .any(|e| matches!(e,Agg::Call(c) if c.is_partial()));
    let title = match (partial, hashed) {
        (true, true) => "Partial HashAggregate",
        (true, false) => "Partial GroupAggregate",
        (false, true) => "HashAggregate",
        (false, false) => "GroupAggregate",
    };
    Some((name.clone(), wrap(title, name, rows)))
}

fn branches(access: &Access<'_>, ranges: &[Range], input: &Node) -> Option<(String, Vec<String>)> {
    let mut nodes = vec![];
    let mut lines = match input {
        Node::Append { children } => {
            nodes.extend(children);
            vec!["Append".into()]
        }
        Node::MergeAppend { .. } => {
            collect(input, &mut nodes);
            vec!["Merge Append".into()]
        }
        _ => return local(access, ranges, 0, input),
    };
    let mut key = None;
    for (n, branch) in nodes.into_iter().enumerate() {
        let (name, rows) = local(access, ranges, n, branch)?;
        if n == 0 {
            if matches!(input, Node::MergeAppend { .. }) {
                lines.push(format!("  Sort Key: {name}"))
            }
            key = Some(name);
        }
        child(&mut lines, rows);
    }
    Some((key?, lines))
}

pub(in super::super) fn render(
    access: &Access<'_>,
    labels: &Labels,
    root: &Node,
) -> Option<Vec<String>> {
    if labels.ranges.len() != 2 {
        return None;
    }
    let (mut input, order) = match root {
        Node::Sort { input, keys, .. } => (project(input), Some(keys)),
        n => (n, None),
    };
    let mut filters = vec![];
    if let Node::Filter {
        input: source,
        predicates,
    } = input
    {
        if labels.having.len() != predicates.len() {
            return None;
        }
        filters.push(format!("  Filter: {}", conjunction(&labels.having)));
        input = source;
    }
    let (key, mut rows) = match input {
        Node::Aggregate {
            input,
            expressions,
            hashed: false,
            keys,
            ..
        } if keys.len() == 1
            && expressions
                .iter()
                .any(|e| matches!(e,Agg::Call(c) if c.is_combine())) =>
        {
            let sorted = matches!(input.as_ref(), Node::Sort { .. });
            let stream = if let Node::Sort { input, .. } = input.as_ref() {
                input.as_ref()
            } else {
                input.as_ref()
            };
            let (name, mut rows) = branches(access, &labels.ranges, stream)?;
            if sorted {
                rows = wrap("Sort", name.clone(), rows)
            }
            let mut result = vec![
                "Finalize GroupAggregate".into(),
                format!("  Group Key: {name}"),
            ];
            result.append(&mut filters);
            child(&mut result, rows);
            (name, result)
        }
        node if filters.is_empty() => branches(access, &labels.ranges, node)?,
        _ => return None,
    };
    if let Some(order) = order {
        let terms = labels
            .targets
            .iter()
            .map(|term| {
                if *term == key {
                    term.clone()
                } else {
                    format!("({term})")
                }
            })
            .collect::<Vec<_>>();
        rows = wrap("Sort", ordered::Labels::keys(&terms, order)?, rows)
    }
    Some(rows)
}
