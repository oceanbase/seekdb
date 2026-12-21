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

//! Describe a parameterized index range union beneath a plain aggregate.
use super::scope::{join, wrap};
use super::*;
use query::{LogicalOperator, Predicate};
use sql_types::postgres::identifier::quote;

pub(in crate::session::explain) struct Labels {
    outer: Range,
    inner: Range,
    field: String,
}

impl Labels {
    pub(in super::super) fn capture(r: catalog::Resolver<'_, '_>, q: &Query<'_>) -> Option<Self> {
        let [a, b] = q.relations.as_slice() else {
            return None;
        };
        if !matches!(q.projection.as_slice(), [item] if matches!(item.expression,Expr::Aggregate(_)))
        {
            return None;
        }
        let tests = match q.sources.single_root() {
            Some(Source::Join { conditions, .. }) if !conditions.is_empty() => conditions,
            _ => &q.filter,
        };
        let [Predicate::Logical {
            operator: LogicalOperator::Or,
            operands,
        }] = tests.as_slice()
        else {
            return None;
        };
        let Expr::Predicate(test) = operands.first()? else {
            return None;
        };
        let Predicate::Compare { left, right, .. } = test.as_ref() else {
            return None;
        };
        let key = [left, right]
            .into_iter()
            .find(|e| matches!(e,Expr::Column(ColumnRef::Column(v)) if v.relation.0 == 1))?;
        Some(Self {
            outer: Range::new(a)?,
            inner: Range::new(b)?,
            field: r.plan_term(None, q, key, false).ok()?,
        })
    }

    pub(in super::super) fn render(self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        let Node::Aggregate { input, keys, .. } = node else {
            return None;
        };
        let (outer, inner, condition) = singleton::nested(project(input))?;
        if !keys.is_empty() || !condition.lateral || !condition.predicates.is_empty() {
            return None;
        }
        let Node::Scan {
            access:
                plan::ScanAccess::Secondary {
                    key: plan::IndexSearch::OuterAny(slots),
                    ..
                },
            ..
        } = inner
        else {
            return None;
        };
        let alias = quote(self.outer.alias.clone());
        let names = slots
            .iter()
            .map(|slot| {
                let column = ordered::input_name(access, outer, slot.0)?;
                Some(format!("{alias}.{column}"))
            })
            .collect::<Option<Vec<_>>>()?
            .join(", ");
        let kind = match condition.output {
            JoinOutput::Matches => "Nested Loop",
            JoinOutput::PreserveLeft { .. } => "Nested Loop Left Join",
            _ => return None,
        };
        let left = vec![self.outer.path(access, outer, false)?];
        let right = vec![
            self.inner.path(access, inner, false)?,
            format!("  Index Cond: ({} = ANY (ARRAY[{names}]))", self.field),
        ];
        Some(wrap("Aggregate", join(kind, None, left, right)))
    }
}
