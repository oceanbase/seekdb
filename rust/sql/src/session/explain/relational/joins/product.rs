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

//! Follow a lateral product after a null-rejecting filter has allowed the
//! planner to move the independent input outside the correlated block.
use super::*;
use query::Predicate;

pub(in crate::session::explain) struct Labels {
    ranges: [Range; 4],
    outer_filter: String,
    equality: String,
    local: String,
}

fn buffer(lines: Vec<String>) -> Vec<String> {
    let mut out = vec!["Materialize".to_owned()];
    child(&mut out, lines);
    out
}

impl Labels {
    pub(in super::super) fn capture(
        resolver: catalog::Resolver<'_, '_>,
        q: &Query<'_>,
    ) -> Option<Self> {
        let [a, RangeTableEntry::Derived {
            query: branch,
            lateral: true,
            ..
        }] = q.relations.as_slice()
        else {
            return None;
        };
        let [RangeTableEntry::Derived { query: pair, .. }, d] = branch.relations.as_slice() else {
            return None;
        };
        let [b, c] = pair.relations.as_slice() else {
            return None;
        };
        let Source::Join {
            kind: JoinKind::Right,
            conditions,
            ..
        } = branch.sources.single_root()?
        else {
            return None;
        };
        let [on] = conditions.as_slice() else {
            return None;
        };
        let [Predicate::Compare {
            left,
            right,
            operator,
            ..
        }] = branch.filter.as_slice()
        else {
            return None;
        };
        if operator.operation() != Some(query::Comparison::Eq) {
            return None;
        }
        let field = |e: &Expr| {
            let Expr::Column(ColumnRef::Column(v)) = e else {
                return None;
            };
            let ColumnIdentity::Output(i) = v.identity else {
                return None;
            };
            match &pair.projection.get(i.0)?.expression {
                e @ Expr::Column(_) => resolver.expanded_plan_term(pair, e, true).ok(),
                Expr::OuterColumn { value, .. } => resolver
                    .expanded_plan_term(q, &Expr::Column(value.clone()), true)
                    .ok(),
                _ => None,
            }
        };
        let [outer] = q.filter.as_slice() else {
            return None;
        };
        Some(Self {
            ranges: [
                Range::new(a)?,
                Range::new(b)?,
                Range::new(c)?,
                Range::new(d)?,
            ],
            outer_filter: resolver
                .expanded_plan_term(q, &Expr::Predicate(Box::new(outer.clone())), false)
                .ok()?,
            equality: format!("({} = {})", field(left)?, field(right)?),
            local: resolver
                .expanded_plan_term(branch, &Expr::Predicate(Box::new(on.clone())), false)
                .ok()?,
        })
    }
    pub(in super::super) fn render(self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        let Node::Join {
            outer,
            inner: Inner::Table(last),
            condition: filtered,
            method: JoinMethod::NestedLoop { probe: None },
        } = node
        else {
            return None;
        };
        if !matches!(filtered.reuse, InnerReuse::Filtered { .. })
            || filtered.predicates.len() != 1
            || filtered.left_nulls.is_some()
        {
            return None;
        }
        let Node::Join {
            outer,
            inner: Inner::Query(q),
            condition: top,
            method: JoinMethod::NestedLoop { probe: None },
        } = &**outer
        else {
            return None;
        };
        if !top.lateral || !top.predicates.is_empty() {
            return None;
        }
        let Node::Filter { input, predicates } = &**outer else {
            return None;
        };
        let Node::Join {
            outer,
            inner: Inner::Table(rhs),
            condition,
            method: JoinMethod::NestedLoop { probe: None },
        } = project(&q.root)
        else {
            return None;
        };
        if predicates.len() != 1
            || condition.reuse != InnerReuse::Materialize
            || condition.predicates.len() != 1
            || condition.parent_width == 0
        {
            return None;
        }
        let [a, b, c, d] = self.ranges;
        let mut pair = vec![
            "Nested Loop".to_owned(),
            format!("  Join Filter: {}", self.equality),
        ];
        child(&mut pair, vec![b.path(access, outer, false)?]);
        child(&mut pair, buffer(vec![c.scan(access, rhs, false)?]));
        let mut parent = vec!["Nested Loop".to_owned()];
        child(
            &mut parent,
            vec![
                a.path(access, input, false)?,
                format!("  Filter: {}", self.outer_filter),
            ],
        );
        child(&mut parent, pair);
        let mut rows = vec!["Nested Loop".to_owned()];
        child(&mut rows, parent);
        child(
            &mut rows,
            buffer(vec![
                d.scan(access, last, false)?,
                format!("  Filter: {}", self.local),
            ]),
        );
        Some(rows)
    }
}
