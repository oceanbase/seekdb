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

//! Display a correlated row ANY evaluated on the former nullable side
//! of a reduced left join.
use super::super::joined_membership::column;
use super::*;
use query::Predicate;

pub(in crate::session::explain) struct Labels {
    build: Range,
    probe: Range,
    sub: Range,
    components: Vec<String>,
    filters: Vec<String>,
}
impl Labels {
    pub(in super::super) fn capture(r: catalog::Resolver<'_, '_>, q: &Query<'_>) -> Option<Self> {
        let [a, b] = q.relations.as_slice() else {
            return None;
        };
        let [sub] = q.subqueries.as_slice() else {
            return None;
        };
        let [table] = sub.relations.as_slice() else {
            return None;
        };
        let [Predicate::Compare {
            left: Expr::Row(fields),
            right: Expr::Quantified { any: true, .. },
            operator,
            ..
        }] = q.filter.as_slice()
        else {
            return None;
        };
        if !matches!(
            q.sources.single_root()?,
            Source::Join {
                kind: JoinKind::Left,
                ..
            }
        ) || fields.len() != sub.projection.len()
            || codegen::key_comparison(*operator) != Some(query::Comparison::Eq)
        {
            return None;
        }
        let components = fields
            .iter()
            .enumerate()
            .map(|(i, e)| {
                let lhs = r.local_plan_term(q, 1, e).ok()?;
                Some(format!("({lhs} = (SubPlan any_1).col{})", i + 1))
            })
            .collect::<Option<_>>()?;
        let filters = sub
            .filter
            .iter()
            .map(|p| {
                r.plan_term(Some(q), sub, &Expr::Predicate(Box::new(p.clone())), false)
                    .ok()
            })
            .collect::<Option<_>>()?;
        Some(Self {
            build: Range::new(a)?,
            probe: Range::new(b)?,
            sub: Range::new(table)?,
            components,
            filters,
        })
    }

    pub(in super::super) fn render(self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        let Node::Join {
            outer,
            inner: Inner::Query(filtered),
            method:
                JoinMethod::HashPairs {
                    keys,
                    build_left: true,
                    ..
                },
            condition,
        } = node
        else {
            return None;
        };
        let [pair] = keys.as_slice() else { return None };
        if !matches!(condition.output, JoinOutput::Matches)
            || !condition.predicates.is_empty()
            || condition.left_nulls.is_some()
        {
            return None;
        }
        let Node::Scan { table: a, .. } = outer.as_ref() else {
            return None;
        };
        let Node::SubqueryFilter {
            outer: probe,
            inner: Inner::Table(sub),
            predicates,
            test:
                plan::SubqueryTest::Quantified {
                    any: true,
                    membership: None,
                    text: None,
                    ..
                },
        } = &filtered.root
        else {
            return None;
        };
        let Node::Scan { table: b, .. } = probe.as_ref() else {
            return None;
        };
        if predicates.len() != self.filters.len() {
            return None;
        }
        let hash = format!(
            "  Hash Cond: ({} = {})",
            column(&self.probe, access, b, pair.1 .0)?,
            column(&self.build, access, a, pair.0 .0)?
        );
        let mut scan = vec![
            self.probe.path(access, probe, false)?,
            format!("  Filter: (ANY {})", conjunction(&self.components)),
        ];
        let mut inner = vec![self.sub.scan(access, sub, false)?];
        if !self.filters.is_empty() {
            inner.push(format!("  Filter: {}", conjunction(&self.filters)))
        }
        scan.extend(
            scope::wrap("SubPlan any_1", inner)
                .into_iter()
                .map(|s| format!("  {s}")),
        );
        Some(scope::join(
            "Hash Join",
            Some(hash),
            scan,
            scope::wrap("Hash", vec![self.build.path(access, outer, false)?]),
        ))
    }
}
