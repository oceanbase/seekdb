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

//! Label local restrictions at their physical scans, including a
//! materialized inner when the optimizer exchanged the two inputs.
use super::*;

pub(in crate::session::explain) struct Labels {
    scans: Vec<(Range, Vec<String>)>,
    tests: Vec<String>,
    materialize: bool,
}

impl Labels {
    pub(in crate::session::explain) fn capture(
        r: catalog::Resolver<'_, '_>,
        q: &Query<'_>,
    ) -> Option<Self> {
        let RangeTableEntry::Table(first) = q.relations.first()? else {
            return None;
        };
        let quals = codegen::LoopQuals::split(q.relations.len(), &q.filter)?;
        let independent = quals.joins.len() + 1 < q.relations.len();
        if !q.order.is_empty() || q.grouping.is_some() || !independent && !q.relations.iter().all(|e|matches!(e,RangeTableEntry::Table(t) if t.id==first.id)) || q.sources.nodes.iter().any(|(_,s)|matches!(s,Source::Join{kind,conditions,..} if *kind!=JoinKind::Inner || !conditions.is_empty())) {return None}
        let label = |p, qualify| {
            r.plan_term(None, q, &Expr::Predicate(Box::new(p)), qualify)
                .ok()
        };
        let mut scans = Vec::new();
        for (table, filters) in q.relations.iter().zip(quals.local) {
            scans.push((
                Range::new(table)?,
                filters
                    .into_iter()
                    .map(|p| label(p, false))
                    .collect::<Option<Vec<_>>>()?,
            ));
        }
        if quals.reverse {
            scans.reverse()
        }
        Some(Self {
            scans,
            tests: quals
                .joins
                .into_iter()
                .map(|p| label(p, true))
                .collect::<Option<_>>()?,
            materialize: quals.materialize,
        })
    }
    fn scan(&self, access: &Access<'_>, node: &Node, pos: usize) -> Option<Vec<String>> {
        let (range, filters) = self.scans.get(pos)?;
        let mut lines = Vec::new();
        let scan = if filters.is_empty() {
            node
        } else {
            let Node::Filter { input, predicates } = node else {
                return None;
            };
            if predicates.len() != filters.len() {
                return None;
            }
            input
        };
        lines.push(range.path(access, scan, false)?);
        if !filters.is_empty() {
            let text = if filters.len() == 1 {
                filters[0].clone()
            } else {
                format!("({})", filters.join(" AND "))
            };
            lines.push(format!("  Filter: {text}"));
        }
        Some(lines)
    }
    fn tree(&self, access: &Access<'_>, node: &Node, pos: usize) -> Option<Vec<String>> {
        if pos == 0 {
            return self.scan(access, node, 0);
        }
        let Node::Join {
            outer,
            inner,
            condition: c,
            method: JoinMethod::NestedLoop { probe: None },
        } = node
        else {
            return None;
        };
        let start = self.scans.len().saturating_sub(self.tests.len());
        let n = if pos < start {
            0
        } else if pos == 1 && self.scans.len() == 2 {
            self.tests.len()
        } else {
            1
        };
        if !matches!(c.output, JoinOutput::Matches)
            || c.predicates.len() != n
            || c.lateral
            || !c.on_probes.is_empty()
        {
            return None;
        }
        let mut right = match inner {
            Inner::Query(q) => self.scan(access, &q.root, pos)?,
            Inner::Table(t) if self.scans[pos].1.is_empty() => {
                vec![self.scans[pos].0.scan(access, t, false)?]
            }
            _ => return None,
        };
        match c.reuse {
            InnerReuse::Materialize if self.materialize => {
                right = scope::wrap("Materialize", right)
            }
            InnerReuse::Scan if !self.materialize => (),
            _ => return None,
        }
        let test = match n {
            0 => None,
            1 => Some(self.tests[pos - start].clone()),
            _ => Some(format!("({})", self.tests.join(" AND "))),
        };
        Some(scope::join(
            "Nested Loop",
            test.map(|test| format!("  Join Filter: {test}")),
            self.tree(access, outer, pos - 1)?,
            right,
        ))
    }
    pub(in crate::session::explain) fn render(
        &self,
        access: &Access<'_>,
        node: &Node,
    ) -> Option<Vec<String>> {
        self.tree(access, project(node), self.scans.len() - 1)
    }
}
