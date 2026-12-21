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

//! Show the point at which a distinct input expands set-returning targets.
use super::*;
use query::{Comparison, Predicate};

pub(in crate::session::explain) struct Labels {
    left: Range,
    right: Range,
    key: String,
    expanded: String,
    underlying: String,
    alias: String,
    targets: Vec<String>,
}

impl Labels {
    pub(in super::super) fn capture(r: catalog::Resolver<'_, '_>, q: &Query<'_>) -> Option<Self> {
        let [table, entry @ RangeTableEntry::Derived {
            query,
            lateral: false,
            ..
        }] = q.relations.as_slice()
        else {
            return None;
        };
        let [base] = query.relations.as_slice() else {
            return None;
        };
        if query.options.distinct_on == 0
            || !query
                .projection
                .iter()
                .any(|p| p.expression.contains_set_returning_call())
            || !q.filter.is_empty()
            || q.grouping.is_some()
            || q.options.distinct
        {
            return None;
        }
        let Source::Join {
            kind: JoinKind::Left,
            conditions,
            ..
        } = q.sources.single_root()?
        else {
            return None;
        };
        let [Predicate::Compare {
            operator,
            left,
            right,
            ..
        }] = conditions.as_slice()
        else {
            return None;
        };
        if codegen::key_comparison(*operator) != Some(Comparison::Eq) {
            return None;
        }
        let (a, b) = if matches!(left,Expr::Column(ColumnRef::Column(v)) if v.relation.0==0) {
            (left, right)
        } else {
            (right, left)
        };
        let Expr::Column(ColumnRef::Column(v)) = b else {
            return None;
        };
        let ColumnIdentity::Output(index) = v.identity else {
            return None;
        };
        if v.relation.0 != 1 {
            return None;
        }
        let name = std::str::from_utf8(entry.visible_name()).ok()?;
        let text = |e: &Expr| r.plan_term(None, q, e, true).ok();
        Some(Self {
            left: Range::new(table)?,
            right: Range::new(base)?,
            key: text(a)?,
            expanded: text(b)?,
            underlying: r
                .plan_term(
                    None,
                    query,
                    &query.projection.get(index.0)?.expression,
                    true,
                )
                .ok()?,
            alias: super::super::quote(name.to_owned()),
            targets: q
                .projection
                .iter()
                .map(|p| text(&p.expression))
                .collect::<Option<_>>()?,
        })
    }

    pub(in super::super) fn render(self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        let (node, order) = if let Node::Sort {
            keys,
            input,
            presorted: 0,
            ..
        } = node
        {
            (
                project(input),
                Some(ordered::Labels::keys(&self.targets, keys)?),
            )
        } else {
            (project(node), None)
        };
        let Node::Join {
            outer,
            inner: Inner::Query(plan),
            condition,
            method,
        } = node
        else {
            return None;
        };
        if !matches!(condition.output, JoinOutput::PreserveLeft { .. })
            || condition.left_nulls.is_some()
            || condition.predicates.len() != 1
            || condition.lateral
        {
            return None;
        }
        let Node::ProjectSet { input, .. } = &plan.root else {
            return None;
        };
        let Node::Distinct { input, .. } = &**input else {
            return None;
        };
        let scan = vec![self.right.path(access, project(input), false)?];
        let sets = scope::wrap("ProjectSet", scope::wrap("Unique", scan));
        let left = vec![self.left.path(access, outer, false)?];
        let lines = match method {
            JoinMethod::Hash { .. } => scope::join(
                "Hash Left Join",
                Some(format!("  Hash Cond: ({} = {})", self.key, self.expanded)),
                left,
                scope::wrap(
                    "Hash",
                    scope::wrap(&format!("Subquery Scan on {}", self.alias), sets),
                ),
            ),
            JoinMethod::Merge { .. } => scope::join(
                "Merge Left Join",
                Some(format!(
                    "  Merge Cond: ({} = {})",
                    self.key, self.underlying
                )),
                sorted(left, &self.key),
                scope::wrap("Materialize", sets),
            ),
            _ => return None,
        };
        Some(if let Some(order) = order {
            sorted(lines, &order)
        } else {
            lines
        })
    }
}
