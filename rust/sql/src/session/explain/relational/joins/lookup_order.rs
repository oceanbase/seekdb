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

//! Explain chains of lateral lookups after join reordering. The final
//! permutation maps each logical input to its physical slot range.
use super::super::quote;
use super::*;
use executor::plan::{IndexSearch, ScanAccess};

pub(in super::super) struct Labels {
    ranges: Vec<Range>,
    residual: String,
    outputs: Vec<String>,
}

fn field(access: &Access<'_>, r: &Range, node: &Node, i: usize) -> Option<String> {
    Some(format!(
        "{}.{}",
        quote(r.alias.clone()),
        ordered::input_name(access, node, i)?
    ))
}
pub(super) fn lookup(access: &Access<'_>, r: &Range, node: &Node, parameter: &str) -> Option<Vec<String>> {
    let Node::Scan {
        access:
            ScanAccess::Secondary {
                index,
                key: IndexSearch::Outer { position: 0, .. },
            },
        ..
    } = node
    else {
        return None;
    };
    let key = access
        .resolver()
        .ok()?
        .index_definition(*index, 1, true)
        .ok()??;
    Some(vec![
        r.scan_path(access, node, false, true)?,
        format!("  Index Cond: ({key} = {parameter})"),
    ])
}
fn product(mut head: Vec<String>, a: Vec<String>, b: Vec<String>) -> Vec<String> {
    child(&mut head, a);
    child(&mut head, b);
    head
}

impl Labels {
    pub(in super::super) fn capture(r: catalog::Resolver<'_, '_>, q: &Query<'_>) -> Option<Self> {
        if !(4..=5).contains(&q.relations.len()) || !q.filter.is_empty() || q.grouping.is_some() {
            return None;
        }
        let ranges = q
            .relations
            .iter()
            .map(Range::new)
            .collect::<Option<Vec<_>>>()?;
        let conditions = q.sources.nodes.iter().find_map(|(_, s)| match s {
            Source::Join {
                kind: JoinKind::Left,
                conditions,
                ..
            } if conditions.len() == 2 => Some(conditions),
            _ => None,
        })?;
        let predicate = conditions.iter().find(|p| {
            let mut local = true;
            (*p).clone().substitute_columns(&mut |v, _| {
                local &= v.relation.0 < 2;
                None
            });
            local
        })?;
        let residual = r
            .plan_term(None, q, &Expr::Predicate(Box::new(predicate.clone())), true)
            .ok()?;
        let outputs = if q.order.is_empty() {
            vec![]
        } else {
            q.projection
                .iter()
                .map(|p| r.plan_term(None, q, &p.expression, true).ok())
                .collect::<Option<_>>()?
        };
        Some(Self {
            ranges,
            residual,
            outputs,
        })
    }
    pub(in super::super) fn render(self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        let (head, mut root) = match node {
            Node::Aggregate {
                input,
                keys,
                hashed: false,
                ..
            } if keys.is_empty() => (vec!["Aggregate".into()], &**input),
            Node::Sort {
                input,
                keys,
                presorted: 0,
                ..
            } => (
                vec![
                    "Sort".into(),
                    format!(
                        "  Sort Key: {}",
                        ordered::Labels::keys(&self.outputs, keys)?
                    ),
                ],
                &**input,
            ),
            _ => return None,
        };
        let mut permutation = None;
        while let Node::Projection { input, expressions } = root {
            if let Projection::Expressions { items, .. } = expressions {
                permutation = Some(items)
            }
            root = input;
        }
        let ProjectionItem::Forward(a_start) = permutation?.first()? else {
            return None;
        };
        let [a, b, c, d, rest @ ..] = self.ranges.as_slice() else {
            return None;
        };
        let parent = if let [e] = rest {
            let (top, branch, cond) = singleton::nested(root)?;
            if !cond.lateral || !matches!(cond.output, JoinOutput::PreserveLeft { .. }) {
                return None;
            }
            root = branch;
            Some((e, top))
        } else {
            None
        };
        let (joined, cscan, cc) = singleton::nested(root)?;
        let (pair, ascan, ac) = singleton::nested(joined)?;
        let (driver, bscan, bc) = singleton::nested(pair)?;
        if !cc.lateral
            || !ac.lateral
            || !bc.lateral
            || cc.predicates.len() != 1
            || !matches!(cc.output, JoinOutput::PreserveLeft { .. })
            || ac.output != JoinOutput::Matches
            || bc.output != JoinOutput::Matches
        {
            return None;
        }
        let Node::Scan {
            table,
            access: ScanAccess::Secondary { index, key },
        } = bscan
        else {
            return None;
        };
        let bplan = match key {
            IndexSearch::OuterBitmap(slot) if parent.is_none() => {
                let value = field(access, d, driver, slot.0)?;
                let (idx, col) = movable::index(access, table, *index)?;
                let clause = format!("({col} = {value})");
                let mut lines = vec![
                    format!("Bitmap Heap Scan on {}", b.relation(access, table, false)?),
                    format!("  Recheck Cond: {clause}"),
                ];
                child(
                    &mut lines,
                    vec![
                        format!("Bitmap Index Scan on {idx}"),
                        format!("  Index Cond: {clause}"),
                    ],
                );
                lines
            }
            IndexSearch::OuterTuple { slots, covered: false } => {
                let (e, top) = parent?;
                let mut keys = vec![];
                for (i, slot) in slots.iter().enumerate() {
                    let col = access
                        .resolver()
                        .ok()?
                        .index_definition(*index, i as i64 + 1, true)
                        .ok()??;
                    let value = if slot.0 < bc.parent_width {
                        field(access, e, top, slot.0)?
                    } else {
                        field(access, d, driver, slot.0 - bc.parent_width)?
                    };
                    keys.push(format!("({col} = {value})"))
                }
                vec![
                    b.scan_path(access, bscan, false, true)?,
                    format!("  Index Cond: {}", conjunction(&keys)),
                ]
            }
            _ => return None,
        };
        let mut lines = product(
            vec!["Nested Loop".into()],
            vec![d.scan_path(access, driver, false, false)?],
            bplan,
        );
        let Node::Join {
            inner: Inner::Query(sub),
            ..
        } = pair
        else {
            return None;
        };
        let b_start = a_start.0.checked_sub(bc.parent_width + sub.output.len())?;
        for (range, scan, outer, source, offset, header) in [
            (a, ascan, b, bscan, b_start, vec!["Nested Loop".into()]),
            (
                c,
                cscan,
                a,
                ascan,
                a_start.0.checked_sub(bc.parent_width)?,
                vec![
                    "Nested Loop Left Join".into(),
                    format!("  Join Filter: {}", self.residual),
                ],
            ),
        ] {
            let Node::Scan {
                access:
                    ScanAccess::Secondary {
                        key: IndexSearch::Outer { slot, .. },
                        ..
                    },
                ..
            } = scan
            else {
                return None;
            };
            let parameter = field(access, outer, source, slot.0.checked_sub(offset)?)?;
            lines = product(header, lines, lookup(access, range, scan, &parameter)?);
        }
        if let Some((e, top)) = parent {
            lines = product(
                vec!["Nested Loop Left Join".into()],
                vec![e.scan_path(access, top, false, false)?],
                lines,
            );
        }
        let mut result = head;
        child(&mut result, lines);
        Some(result)
    }
}
