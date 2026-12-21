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

//! Label a function scan filtered by a projected column of its left input.
use super::super::quote;
use super::*;
use query::{Function, Predicate};

pub(in crate::session::explain) struct Labels {
    base: Range,
    generator: String,
    predicate: String,
}

impl Labels {
    pub(in super::super) fn capture(r: catalog::Resolver<'_, '_>, q: &Query<'_>) -> Option<Self> {
        let [RangeTableEntry::Derived { query, .. }, RangeTableEntry::Generator {
            argument:
                Expr::Call {
                    function: Function::Procedure(proc),
                    ..
                },
            columns,
            alias,
            ordinality: false,
            ..
        }] = q.relations.as_slice()
        else {
            return None;
        };
        let [entry] = query.relations.as_slice() else {
            return None;
        };
        let [field] = columns.as_slice() else {
            return None;
        };
        let [p @ Predicate::Compare { .. }] = q.filter.as_slice() else {
            return None;
        };
        if q.grouping.is_some()
            || q.options.distinct
            || !q.order.is_empty()
            || !query.filter.is_empty()
        {
            return None;
        }
        let projected = query
            .projection
            .iter()
            .map(|p| r.plan_term(None, query, &p.expression, true).ok())
            .collect::<Option<Vec<_>>>()?;
        let fields = [
            projected,
            vec![quote(String::from_utf8(field.clone()).ok()?)],
        ];
        let predicate = r
            .input_plan_term(q, &fields, &Expr::Predicate(Box::new(p.clone())))
            .ok()?;
        let name = r.function_label(proc.oid).ok()?;
        let alias = quote(String::from_utf8(alias.to_vec()).ok()?);
        let generator = if name == alias {
            name
        } else {
            format!("{name} {alias}")
        };
        Some(Self {
            base: Range::new(entry)?,
            generator,
            predicate,
        })
    }
    pub(in super::super) fn render(self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        let (outer, Node::Filter { input, predicates }, condition) = singleton::nested(node)?
        else {
            return None;
        };
        if !condition.lateral
            || !matches!(condition.output, JoinOutput::Matches)
            || predicates.len() != 1
            || !matches!(&**input, Node::FunctionScan { .. })
        {
            return None;
        }
        Some(scope::join(
            "Nested Loop",
            None,
            vec![self.base.path(access, project(outer), false)?],
            vec![
                format!("Function Scan on {}", self.generator),
                format!("  Filter: {}", self.predicate),
            ],
        ))
    }
}
