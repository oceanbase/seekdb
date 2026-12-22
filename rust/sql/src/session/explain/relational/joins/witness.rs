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

//! Match the physical index chain against the proven boolean projection.
use super::*;
use query::{Predicate, RelationIndex};

pub(in crate::session::explain) struct Labels {
    first: Range,
    seed: String,
    edges: Vec<(Range, String)>,
    gate: Option<String>,
}

impl Labels {
    pub(in super::super) fn capture(
        resolver: catalog::Resolver<'_, '_>,
        q: &Query<'_>,
    ) -> Option<Self> {
        let path = optimizer::witness::prove(q)?;
        let seed = resolver
            .expanded_plan_term(
                q,
                &Expr::Predicate(Box::new(q.filter[path.seed].clone())),
                false,
            )
            .ok()?;
        let mut blocks = vec![q];
        let mut edges = Vec::new();
        let field = |block: &Query<'_>, mut v: query::Var, qualified| {
            v.relation = RelationIndex(0);
            resolver
                .expanded_plan_term(block, &Expr::Column(ColumnRef::Column(v)), qualified)
                .ok()
        };
        for edge in path.edges {
            let Predicate::Compare {
                left: Expr::Column(ColumnRef::Column(a)),
                right: Expr::Column(ColumnRef::Column(b)),
                ..
            } = edge
            else {
                return None;
            };
            let parent = *blocks.last()?;
            let RangeTableEntry::Derived { query: child, .. } = parent.relations.get(1)? else {
                return None;
            };
            let condition = format!(
                "({} = {})",
                field(child, b, false)?,
                field(parent, a, true)?
            );
            edges.push((Range::new(child.relations.first()?)?, condition));
            blocks.push(child);
        }
        let mut gates = path
            .gates
            .into_iter()
            .map(|v| field(blocks.get(v.relation.0)?, v, true))
            .collect::<Option<Vec<_>>>()?;
        let gate = (!gates.is_empty()).then(|| {
            gates.push("true".to_owned());
            format!("({})", gates.join(" AND "))
        });
        Some(Self {
            first: Range::new(q.relations.first()?)?,
            seed,
            edges,
            gate,
        })
    }

    pub(in super::super) fn render(&self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        let mut current = node;
        let mut probes = Vec::new();
        for (i, (range, condition)) in self.edges.iter().enumerate().rev() {
            let gate = self.gate.as_ref().filter(|_| i + 1 == self.edges.len());
            let (scan, outer) = match current {
                Node::IndexNestedLoopJoin(join)
                    if join.condition.predicates.len() == 1 + usize::from(gate.is_some()) =>
                {
                    let binding = access.binding(&join.inner.table).ok()?;
                    let (_, leaf) = binding.leaves().next()?;
                    let index = leaf.logical_indexes().find(|i| i.oid == join.inner.index)?;
                    let name = super::super::quote(String::from_utf8(index.name.to_vec()).ok()?);
                    let relation = range.relation(access, &join.inner.table, false)?;
                    (
                        format!("Index Scan using {name} on {relation}"),
                        &*join.outer,
                    )
                }
                Node::Join {
                    outer,
                    inner: Inner::Query(plan),
                    method: JoinMethod::NestedLoop { probe: None },
                    condition: c,
                    ..
                } if c.lateral
                    && c.predicates.len() == 1 + usize::from(gate.is_some())
                    && matches!(
                        &plan.root,
                        Node::Scan {
                            access: plan::ScanAccess::Secondary {
                                key: plan::IndexSearch::Outer { covered: true, .. },
                                ..
                            },
                            ..
                        }
                    ) =>
                {
                    (range.path(access, &plan.root, false)?, &**outer)
                }
                _ => return None,
            };
            let mut lines = vec![scan, format!("  Index Cond: {condition}")];
            if let Some(gate) = gate {
                lines.push(format!("  Filter: {gate}"));
            }
            probes.push(lines);
            current = outer;
        }
        let Node::Filter { input, predicates } = current else {
            return None;
        };
        if predicates.len() != 1
            || !matches!(
                &**input,
                Node::Scan {
                    access: plan::ScanAccess::Secondary {
                        key: plan::IndexSearch::Point(_),
                        ..
                    },
                    ..
                }
            )
        {
            return None;
        }
        let mut lines = vec![
            self.first.path(access, input, false)?,
            format!("  Index Cond: {}", self.seed),
        ];
        for probe in probes.into_iter().rev() {
            let mut parent = vec!["Nested Loop".to_owned()];
            child(&mut parent, lines);
            child(&mut parent, probe);
            lines = parent;
        }
        Some(lines)
    }
}
