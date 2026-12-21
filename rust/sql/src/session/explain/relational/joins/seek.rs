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

//! Render a parameterized index lookup followed by a join to its caller.
use super::scope::{join, wrap};
use super::*;
use query::Predicate;

pub(in crate::session::explain) struct Labels {
    caller: Range,
    driver: Range,
    target: Range,
    key: String,
    check: String,
}

impl Labels {
    pub(in super::super) fn capture(r: catalog::Resolver<'_, '_>, q: &Query<'_>) -> Option<Self> {
        let [caller, RangeTableEntry::Derived {
            query: sub,
            lateral: true,
            ..
        }] = q.relations.as_slice()
        else {
            return None;
        };
        let [driver, RangeTableEntry::Derived {
            query: one,
            lateral: true,
            ..
        }, target] = sub.relations.as_slice()
        else {
            return None;
        };
        let [value] = one.projection.as_slice() else {
            return None;
        };
        let [Predicate::Compare { left, right, .. }] = sub.filter.as_slice() else {
            return None;
        };
        let e = match left {
            Expr::Column(ColumnRef::Column(v)) if v.relation.0 == 2 => right,
            _ => left,
        };
        let label = r.plan_term(Some(sub), one, &value.expression, true).ok()?;
        let names = [vec![], vec![format!("({label})")], vec![]];
        let key = r.input_plan_term(sub, &names, e).ok()?;
        let mut checks = sub
            .sources
            .nodes
            .iter()
            .filter_map(|(_, s)| match s {
                Source::Join { conditions, .. } => Some(conditions.iter()),
                _ => None,
            })
            .flatten();
        let test = checks.next()?;
        if checks.next().is_some() {
            return None;
        }
        let check = r
            .plan_term(Some(q), sub, &Expr::Predicate(Box::new(test.clone())), true)
            .ok()?;
        Some(Self {
            caller: Range::new(caller)?,
            driver: Range::new(driver)?,
            target: Range::new(target)?,
            key,
            check,
        })
    }

    pub(in super::super) fn render(self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        let Node::Aggregate { input, keys, .. } = node else {
            return None;
        };
        let Node::Join {
            outer,
            inner: Inner::Table(caller),
            condition,
            method: JoinMethod::NestedLoop { probe: None },
        } = project(input)
        else {
            return None;
        };
        let (driver, branch, bind) = singleton::nested(outer)?;
        let Node::IndexNestedLoopJoin(probe) = branch else {
            return None;
        };
        let Node::BindOuter { input } = project(&probe.outer) else {
            return None;
        };
        if !keys.is_empty()
            || !matches!(**input, Node::OneRow)
            || !bind.lateral
            || !bind.predicates.is_empty()
            || condition.reuse != InnerReuse::Materialize
            || !matches!(condition.output, JoinOutput::Matches)
            || condition.predicates.len() != 1
            || probe.condition.predicates.len() != 1
            || probe.suffix.is_some()
        {
            return None;
        }
        let table = &probe.inner.table;
        let (idx, col) = movable::index(access, table, probe.inner.index)?;
        let seek = vec![
            format!(
                "Index Scan using {idx} on {}",
                self.target.relation(access, table, false)?
            ),
            format!("  Index Cond: ({col} = {})", self.key),
        ];
        let local = join("Nested Loop", None, vec!["Result".to_owned()], seek);
        let drive = join(
            "Nested Loop",
            None,
            vec![self.driver.path(access, driver, false)?],
            local,
        );
        let caller = wrap(
            "Materialize",
            vec![self.caller.scan(access, caller, false)?],
        );
        Some(wrap(
            "Aggregate",
            join(
                "Nested Loop",
                Some(format!("  Join Filter: {}", self.check)),
                drive,
                caller,
            ),
        ))
    }
}
