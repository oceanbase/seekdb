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

//! A filtered index probe feeding a product with a buffered scan.
use super::*;
use query::Predicate;
use sql_types::postgres::identifier::quote;

pub(in crate::session::explain) struct Labels {
    driver: Range,
    probe: Range,
    buffer: Range,
    restriction: String,
    test: String,
}
impl Labels {
    pub(in super::super) fn capture(r: catalog::Resolver<'_, '_>, q: &Query<'_>) -> Option<Self> {
        let [RangeTableEntry::Derived {
            query: sub,
            lateral: false,
            ..
        }, table] = q.relations.as_slice()
        else {
            return None;
        };
        let [a, b] = sub.relations.as_slice() else {
            return None;
        };
        if !q.filter.is_empty()
            || !q.order.is_empty()
            || q.grouping.is_some()
            || !sub.filter.is_empty()
        {
            return None;
        }
        let Source::Join {
            kind: JoinKind::Inner,
            conditions,
            ..
        } = q.sources.single_root()?
        else {
            return None;
        };
        let [on] = conditions.as_slice() else {
            return None;
        };
        let Source::Join {
            kind: JoinKind::Inner,
            conditions,
            ..
        } = sub.sources.single_root()?
        else {
            return None;
        };
        let [Predicate::Compare { operator, .. }, restriction] = conditions.as_slice() else {
            return None;
        };
        if codegen::key_comparison(*operator) != Some(query::Comparison::Eq) {
            return None;
        }
        fn local(e: &Expr) -> bool {
            match e {
                Expr::Column(ColumnRef::Column(v)) => v.relation.0 == 1,
                Expr::Column(_) | Expr::OuterColumn { .. } | Expr::Subquery { .. } => false,
                _ => !e.any_child(|c| !local(c)),
            }
        }
        if restriction.any_child(|e| !local(e)) {
            return None;
        }
        let fields = sub
            .projection
            .iter()
            .map(|p| r.plan_term(None, sub, &p.expression, true).ok())
            .collect::<Option<Vec<_>>>()?;
        Some(Self {
            driver: Range::new(a)?,
            probe: Range::new(b)?,
            buffer: Range::new(table)?,
            restriction: r
                .local_plan_term(sub, 1, &Expr::Predicate(Box::new(restriction.clone())))
                .ok()?,
            test: r
                .input_plan_term(q, &[fields, vec![]], &Expr::Predicate(Box::new(on.clone())))
                .ok()?,
        })
    }
    pub(in super::super) fn render(self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        let Node::Join {
            outer,
            inner: Inner::Table(table),
            condition,
            method: JoinMethod::NestedLoop { probe: None },
        } = node
        else {
            return None;
        };
        let Node::IndexNestedLoopJoin(join) = project(outer) else {
            return None;
        };
        if condition.reuse != InnerReuse::Materialize
            || !matches!(condition.output, JoinOutput::Matches)
            || condition.predicates.len() != 1
            || join.condition.predicates.len() != 2
            || !matches!(join.condition.output, JoinOutput::Matches)
            || join.suffix.is_some()
        {
            return None;
        }
        let left = self.driver.path(access, &join.outer, false)?;
        let field = ordered::input_name(access, &join.outer, join.outer_slot.0)?;
        let (index, key) = movable::index(access, &join.inner.table, join.inner.index)?;
        let relation = self.probe.relation(access, &join.inner.table, false)?;
        let lookup = vec![
            format!("Index Scan using {index} on {relation}"),
            format!(
                "  Index Cond: ({key} = {}.{field})",
                quote(self.driver.alias)
            ),
            format!("  Filter: {}", self.restriction),
        ];
        let small = scope::wrap("Materialize", vec![self.buffer.scan(access, table, false)?]);
        Some(scope::join(
            "Nested Loop",
            Some(format!("  Join Filter: {}", self.test)),
            scope::join("Nested Loop", None, vec![left], lookup),
            small,
        ))
    }
}
