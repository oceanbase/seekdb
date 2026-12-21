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

//! A post-join filter over an indexed anti join with a projected constant.
use super::super::joined_membership::column;
use super::*;
use query::Predicate;

pub(in crate::session::explain) struct Labels {
    candidate: Range,
    excluded: Range,
    filter: String,
    field: String,
    not_null: bool,
}

impl Labels {
    pub(in super::super) fn capture(r: catalog::Resolver<'_, '_>, q: &Query<'_>) -> Option<Self> {
        let [_, RangeTableEntry::Derived {
            query: branch,
            lateral: false,
            ..
        }] = q.relations.as_slice()
        else {
            return None;
        };
        let [a] = branch.relations.as_slice() else {
            return None;
        };
        let [sub] = branch.subqueries.as_slice() else {
            return None;
        };
        let [b] = sub.relations.as_slice() else {
            return None;
        };
        let [test @ Predicate::Compare { .. }] = q.filter.as_slice() else {
            return None;
        };
        let names = branch
            .projection
            .iter()
            .map(|item| r.plan_term(Some(q), branch, &item.expression, true).ok())
            .collect::<Option<Vec<_>>>()?;
        let filter = r
            .input_plan_term(
                q,
                &[vec![], names],
                &Expr::Predicate(Box::new(test.clone())),
            )
            .ok()?;
        let (key, not_null) = match sub.filter.as_slice() {
            [Predicate::Compare {
                left: Expr::OuterColumn { .. },
                right,
                ..
            }] => (right, false),
            [Predicate::Compare {
                left,
                right: Expr::OuterColumn { .. },
                ..
            }] => (left, false),
            [Predicate::NullTest {
                operand,
                negated: true,
            }] => (operand, true),
            [] => (&sub.projection.first()?.expression, false),
            _ => return None,
        };
        Some(Self {
            candidate: Range::new(a)?,
            excluded: Range::new(b)?,
            filter,
            field: r.plan_term(Some(branch), sub, key, false).ok()?,
            not_null,
        })
    }

    pub(in super::super) fn render(self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        let Node::Filter { input, predicates } = node else {
            return None;
        };
        let (outer, inner, c) = singleton::nested(project(input))?;
        if predicates.len() != 1 || !c.lateral || !matches!(c.output, JoinOutput::Anti) {
            return None;
        }
        let Node::Scan { table, .. } = outer else {
            return None;
        };
        let Node::Scan {
            access:
                plan::ScanAccess::Secondary {
                    key:
                        plan::IndexSearch::Outer {
                            slot,
                            position: 0,
                            covered: true,
                        },
                    ..
                },
            ..
        } = inner
        else {
            return None;
        };
        let probe = column(&self.candidate, access, table, slot.0)?;
        let key = self.field;
        let mut cond = format!("({key} = {probe})");
        if self.not_null {
            if c.predicates.is_empty() {
                return None;
            }
            cond = format!("({cond} AND ({key} IS NOT NULL))");
        }
        Some(scope::join(
            "Nested Loop Anti Join",
            Some(format!("  Filter: {}", self.filter)),
            vec![self.candidate.path(access, outer, false)?],
            vec![
                self.excluded.path(access, inner, false)?,
                format!("  Index Cond: {cond}"),
            ],
        ))
    }
}
