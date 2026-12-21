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

//! A filtered derived input, optionally dependent on an earlier row.
use super::*;

pub(in crate::session::explain) struct Labels {
    driver: Range,
    filtered: Range,
    tail: Range,
    predicate: String,
    lateral: bool,
}
impl Labels {
    pub(in super::super) fn capture(r: catalog::Resolver<'_, '_>, q: &Query<'_>) -> Option<Self> {
        let [a, RangeTableEntry::Derived {
            query: sub,
            lateral,
            ..
        }, c] = q.relations.as_slice()
        else {
            return None;
        };
        if !q.filter.is_empty()
            || !q.order.is_empty()
            || q.grouping.is_some()
            || sub.limit.is_some()
            || sub.grouping.is_some()
        {
            return None;
        }
        let [b] = sub.relations.as_slice() else {
            return None;
        };
        let [p] = sub.filter.as_slice() else {
            return None;
        };
        let Source::Join {
            kind: JoinKind::Left,
            left,
            ..
        } = q.sources.single_root()?
        else {
            return None;
        };
        if !matches!(q.sources.get(*left),Some(Source::Join{kind:JoinKind::Inner,conditions,..}) if conditions.is_empty())
        {
            return None;
        }
        let predicate = r
            .plan_term(Some(q), sub, &Expr::Predicate(Box::new(p.clone())), false)
            .ok()?;
        Some(Self {
            driver: Range::new(a)?,
            filtered: Range::new(b)?,
            tail: Range::new(c)?,
            predicate,
            lateral: *lateral,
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
        if !matches!(condition.output, JoinOutput::PreserveLeft { .. })
            || condition.left_nulls.is_some()
            || !condition.predicates.is_empty()
        {
            return None;
        }
        let (a, b, join) = singleton::nested(outer)?;
        if join.lateral != self.lateral
            || !matches!(join.output, JoinOutput::Matches)
            || !join.predicates.is_empty()
        {
            return None;
        }
        let Node::Filter { input, predicates } = project(b) else {
            return None;
        };
        if predicates.len() != 1 {
            return None;
        }
        let scan = match (self.lateral, input.as_ref()) {
            (true, Node::BindOuter { input }) => input.as_ref(),
            (false, scan) => scan,
            _ => return None,
        };
        let filtered = vec![
            self.filtered.path(access, scan, false)?,
            format!("  Filter: {}", self.predicate),
        ];
        let left = scope::join(
            "Nested Loop",
            None,
            vec![self.driver.path(access, a, false)?],
            preserved::replay(filtered, join.reuse)?,
        );
        let right =
            preserved::replay(vec![self.tail.scan(access, table, false)?], condition.reuse)?;
        Some(scope::join("Nested Loop Left Join", None, left, right))
    }
}
