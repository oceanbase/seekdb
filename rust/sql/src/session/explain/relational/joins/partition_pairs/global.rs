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

//! Whole-parent probes and joins with a partitionwise subplan.
use super::*;

pub(super) fn render(
    access: &Access<'_>,
    ranges: &[Range],
    mut node: &Node,
) -> Option<Vec<String>> {
    let mut permutation = None;
    while let Some((input, items)) = singleton::items(node) {
        permutation = Some(items);
        node = input;
    }
    let Node::Join {
        outer,
        inner: Inner::Query(inner),
        condition: c,
        method,
    } = node
    else {
        return None;
    };
    if !c.predicates.is_empty() || c.left_nulls.is_some() || !c.on_probes.is_empty() {
        return None;
    }
    match (ranges, method, c.output) {
        ([a, b], JoinMethod::NestedLoop { probe: None }, JoinOutput::PreserveLeft { .. })
            if c.lateral =>
        {
            let Node::Append { children } = &inner.root else {
                return None;
            };
            let mut driver = None;
            let mut scans = vec!["Append".into()];
            for (i, input) in children.iter().enumerate() {
                let Node::Scan {
                    table,
                    access:
                        plan::ScanAccess::Secondary {
                            index,
                            key: plan::IndexSearch::OuterSigned { slot, comparison },
                        },
                } = input
                else {
                    return None;
                };
                let binding = access.binding(table).ok()?;
                let (_, child_table) = binding.leaves().next()?;
                let idx = child_table.logical_indexes().find(|k| k.oid == *index)?;
                let name = quote(String::from_utf8(idx.name.to_vec()).ok()?);
                let label = nested::numbered(b, i + 1).relation(access, table, false)?;
                let key = access
                    .resolver()
                    .ok()?
                    .index_definition(*index, 1, true)
                    .ok()??;
                let (lines, value) = leaf(access, a, 0, outer, slot.0)?;
                driver = Some(lines);
                child(
                    &mut scans,
                    vec![
                        format!("Index Scan using {name} on {label}"),
                        format!("  Index Cond: ({key} {} {value})", comparison.symbol()),
                    ],
                );
            }
            Some(scope::join("Nested Loop Left Join", None, driver?, scans))
        }
        (
            [a, b, d],
            JoinMethod::HashPairs {
                keys,
                build_left,
                widths: total,
            },
            JoinOutput::Matches,
        ) if !c.lateral => {
            let [(l, r)] = keys.as_slice() else {
                return None;
            };
            let sources = [a, d].map(|t| Range {
                alias: t.alias.clone(),
                schema: t.schema.clone(),
            });
            let (local, first) = match outer.as_ref() {
                Node::Append { children } => {
                    let mut lines = vec!["Append".into()];
                    for (i, branch) in children.iter().enumerate() {
                        child(&mut lines, subtree(access, &sources, i + 1, branch)?);
                    }
                    (lines, children.first()?)
                }
                n => (subtree(access, &sources, 0, n)?, n),
            };
            let Node::Join {
                outer: base,
                method: JoinMethod::HashPairs { widths, .. },
                ..
            } = first
            else {
                return None;
            };
            let (x, y, z) = (widths.0, total.1, widths.1);
            let items = permutation?;
            let order = (0..x).chain(x + z..x + z + y).chain(x..x + z);
            if total.0 != x + z
                || items.len() != x + y + z
                || !items
                    .iter()
                    .zip(order)
                    .all(|(item, i)| matches!(item,ProjectionItem::Forward(s) if s.0==i))
            {
                return None;
            }
            if l.0 >= widths.0 {
                return None;
            }
            let x = levels::key(access, base, l.0, leaf(access, a, 0, base, l.0)?.1)?;
            let (global, y) = leaf(access, b, 0, &inner.root, r.0)?;
            let y = levels::key(access, &inner.root, r.0, y)?;
            let (probe, x, build, y) = if *build_left {
                (global, y, local, x)
            } else {
                (local, x, global, y)
            };
            Some(scope::join(
                "Hash Join",
                Some(format!("  Hash Cond: ({x} = {y})")),
                probe,
                scope::wrap("Hash", build),
            ))
        }
        _ => None,
    }
}
