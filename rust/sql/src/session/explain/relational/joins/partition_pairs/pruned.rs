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

//! Show independent input pruning and the post-join restriction.
use super::*;
pub(super) fn render(access: &Access<'_>, labels: &Labels, root: &Node) -> Option<Vec<String>> {
    let ranges = &labels.ranges;
    if let Node::Aggregate {
        hashed: false,
        input,
        keys,
        ..
    } = root
    {
        let Node::Sort { input, .. } = input.as_ref() else {
            return None;
        };
        if !matches!(input.as_ref(),Node::Values{rows} if rows.is_empty()) {
            return None;
        }
        let [a, b] = ranges.as_slice() else {
            return None;
        };
        let names = ordered::Labels::keys(&labels.targets, keys)?;
        let mut sort = vec!["Sort".into(), format!("  Sort Key: {names}")];
        child(
            &mut sort,
            vec![
                "Result".into(),
                format!(
                    "  Replaces: Join on {}, {}",
                    quote(b.alias.clone()),
                    quote(a.alias.clone())
                ),
                "  One-Time Filter: false".into(),
            ],
        );
        let mut lines = vec!["GroupAggregate".into(), format!("  Group Key: {names}")];
        child(&mut lines, sort);
        return Some(lines);
    }
    let Node::Sort {
        input, keys: order, ..
    } = root
    else {
        return None;
    };
    let Node::Aggregate {
        input,
        hashed: true,
        keys,
        ..
    } = input.as_ref()
    else {
        return None;
    };
    let (
        Node::Filter {
            input: join,
            predicates,
        },
        items,
    ) = singleton::items(input)?
    else {
        return None;
    };
    let field = |slot| prefix_key(access, ranges, 0, join, slot);
    let mut names = vec![String::new(); items.len()];
    for k in keys {
        let ProjectionItem::Forward(slot) = items.get(k.slot.0)? else {
            return None;
        };
        names[k.slot.0] = field(slot.0)?;
    }
    let mut rows = subtree(access, ranges, 0, join)?;
    let tests = predicates
        .iter()
        .map(|p| predicate(p, &field))
        .collect::<Option<Vec<_>>>()?;
    rows.insert(2, format!("  Filter: {}", conjunction(&tests)));
    let mut agg = vec![
        "HashAggregate".into(),
        format!("  Group Key: {}", ordered::Labels::keys(&names, keys)?),
    ];
    child(&mut agg, rows);
    let mut sort = vec![
        "Sort".into(),
        format!(
            "  Sort Key: {}",
            ordered::Labels::keys(&labels.targets, order)?
        ),
    ];
    child(&mut sort, agg);
    Some(sort)
}
