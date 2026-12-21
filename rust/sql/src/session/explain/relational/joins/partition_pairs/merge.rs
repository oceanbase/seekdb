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

//! Resolve the sorted key at each input, including internal slots
//! retained through the first merge for the next outer join.
use super::*;

struct Branch {
    lines: Vec<String>,
    keys: Vec<Option<String>>,
}
impl Branch {
    fn field(&self, s: usize) -> Option<String> {
        self.keys.get(s)?.clone()
    }
}

fn walk(access: &Access<'_>, ranges: &[Range], node: &Node) -> Option<Branch> {
    if let Node::Sort {
        input,
        keys,
        input_layout,
        ..
    } = node
    {
        let [key] = keys.as_slice() else { return None };
        if key.descending || key.nulls_first {
            return None;
        }
        let slot = key.slot.0;
        let (source, name) = if let [range] = ranges {
            let (scan, mut name) = leaf(access, range, 0, input, slot)?;
            if singleton::items(input).is_some_and(|(_, items)| {
                matches!(items.get(slot), Some(ProjectionItem::Compute { .. }))
            }) {
                name = format!("({name})");
            }
            (scan, name)
        } else {
            let nested = walk(access, ranges, input)?;
            let name = nested.field(slot)?;
            (nested.lines, name)
        };
        let mut keys = vec![None; input_layout.columns().len()];
        *keys.get_mut(slot)? = Some(name.clone());
        let mut lines = vec!["Sort".into(), format!("  Sort Key: {name}")];
        child(&mut lines, source);
        return Some(Branch { lines, keys });
    }
    if let Some((input, items)) = singleton::items(node) {
        let mut branch = walk(access, ranges, input)?;
        branch.keys = items
            .iter()
            .map(|item| match item {
                ProjectionItem::Forward(slot) => branch.keys.get(slot.0).cloned(),
                _ => None,
            })
            .collect::<Option<_>>()?;
        return Some(branch);
    }
    let Node::Join {
        outer,
        inner: Inner::Query(inner),
        method: JoinMethod::Merge { keys },
        condition: c,
    } = node
    else {
        return None;
    };
    let [(x, y)] = keys.as_slice() else {
        return None;
    };
    if ranges.len() < 2
        || !c.predicates.is_empty()
        || c.left_nulls.is_some()
        || !c.on_probes.is_empty()
    {
        return None;
    }
    let (kind, split) = match c.output {
        JoinOutput::Semi => ("Semi", 1),
        JoinOutput::PreserveLeft { .. } => ("Left", ranges.len() - 1),
        _ => return None,
    };
    let mut left = walk(access, &ranges[..split], outer)?;
    let right = walk(access, &ranges[split..], &inner.root)?;
    let mut lines = vec![
        format!("Merge {kind} Join"),
        format!(
            "  Merge Cond: ({} = {})",
            left.field(x.0)?,
            right.field(y.0)?
        ),
    ];
    child(&mut lines, left.lines);
    child(&mut lines, right.lines);
    if c.output != JoinOutput::Semi {
        left.keys.extend(right.keys)
    }
    Some(Branch {
        lines,
        keys: left.keys,
    })
}

pub(super) fn semi(
    access: &Access<'_>,
    ranges: &[Range],
    node: &Node,
    order: usize,
) -> Option<Vec<String>> {
    let result = walk(access, ranges, node)?;
    result.field(order)?;
    Some(result.lines)
}

pub(super) fn preserved(
    access: &Access<'_>,
    ranges: &[Range],
    number: usize,
    node: &Node,
) -> Option<Vec<String>> {
    let [a, b, c] = ranges else { return None };
    let (join, visible) = singleton::items(node)?;
    let Node::Join {
        outer,
        method: JoinMethod::Merge { .. },
        ..
    } = join
    else {
        return None;
    };
    let Node::Sort { input, .. } = outer.as_ref() else {
        return None;
    };
    let Node::Join { outer: first, .. } = input.as_ref() else {
        return None;
    };
    let Node::Sort { input_layout, .. } = first.as_ref() else {
        return None;
    };
    let width = input_layout.columns().len();
    if number == 0
        || width == 0
        || width > visible.len() + 1
        || !visible
            .iter()
            .zip((width..visible.len() + 1).chain(0..width - 1))
            .all(|(item, i)| matches!(item,ProjectionItem::Forward(s) if s.0==i))
    {
        return None;
    }
    let labels = [c, a, b].map(|r| nested::numbered(r, number));
    Some(walk(access, &labels, join)?.lines)
}

pub(super) fn incremental(
    access: &Access<'_>,
    ranges: &[Range],
    root: &Node,
) -> Option<Vec<String>> {
    let Node::Sort {
        input,
        keys,
        presorted: 1,
        ..
    } = root
    else {
        return None;
    };
    let (join, items) = singleton::items(input)?;
    let Node::Join {
        outer,
        inner: Inner::Query(inner),
        method: JoinMethod::Merge { .. },
        condition,
        ..
    } = join
    else {
        return None;
    };
    let Node::Sort {
        input: left,
        input_layout,
        ..
    } = outer.as_ref()
    else {
        return None;
    };
    let Node::Sort { input: right, .. } = &inner.root else {
        return None;
    };
    let [a, b] = ranges else { return None };
    if !matches!(condition.output, JoinOutput::PreserveLeft { .. })
        || !matches!(left.as_ref(), Node::Append { .. })
        || !matches!(right.as_ref(), Node::Append { .. })
    {
        return None;
    }
    let branch = walk(access, ranges, join)?;
    let mut labels = Vec::new();
    for item in items {
        let ProjectionItem::Forward(slot) = item else {
            return None;
        };
        labels.push(if slot.0 < input_layout.columns().len() {
            leaf(access, a, 0, left, slot.0)?.1
        } else {
            leaf(access, b, 0, right, slot.0 - input_layout.columns().len())?.1
        })
    }
    let mut lines = vec![
        "Incremental Sort".into(),
        format!("  Sort Key: {}", ordered::Labels::keys(&labels, keys)?),
        format!(
            "  Presorted Key: {}",
            ordered::Labels::keys(&labels, keys.get(..1)?)?
        ),
    ];
    child(&mut lines, branch.lines);
    Some(lines)
}
