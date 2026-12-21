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

//! A VALUES parameter can select the membership input once for all
//! candidate rows in the current lateral invocation.
use super::*;
use executor::plan::{IndexSearch, ScanAccess};
use query::Predicate;

pub(in crate::session::explain) struct Labels {
    driver: Range,
    lookup: Range,
    parameters: Vec<String>,
    output: String,
    projected: String,
    subject: String,
    candidate: String,
    key: String,
}

impl Labels {
    pub(in super::super) fn capture(r: catalog::Resolver<'_, '_>, q: &Query<'_>) -> Option<Self> {
        let [RangeTableEntry::Derived { query: values, .. }, RangeTableEntry::Derived {
            query: local,
            lateral: true,
            ..
        }] = q.relations.as_slice()
        else {
            return None;
        };
        if !values.options.values_list
            || !q.order.is_empty()
            || q.grouping.is_some()
            || q.options.distinct
            || !q.filter.is_empty()
        {
            return None;
        }
        let [scan] = local.relations.as_slice() else {
            return None;
        };
        let [sub] = local.subqueries.as_slice() else {
            return None;
        };
        let [index] = sub.relations.as_slice() else {
            return None;
        };
        let [Predicate::Compare {
            left: lhs,
            right: Expr::Quantified { any: true, .. },
            ..
        }] = local.filter.as_slice()
        else {
            return None;
        };
        let [Predicate::Compare { left, right, .. }] = sub.filter.as_slice() else {
            return None;
        };
        let lookup_key = [left, right]
            .into_iter()
            .find(|e| matches!(e, Expr::Column(_)))?;
        let [value] = sub.projection.as_slice() else {
            return None;
        };
        let parameters = (1..=values.projection.len())
            .map(|i| format!(r#""*VALUES*".column{i}"#))
            .collect::<Vec<_>>();
        let fields = local
            .projection
            .iter()
            .map(|p| r.plan_term(None, local, &p.expression, true).ok())
            .collect::<Option<Vec<_>>>()?;
        let projected = fields.join(", ");
        let labels = [parameters.clone(), fields];
        let output = q
            .projection
            .iter()
            .map(|p| r.input_plan_term(q, &labels, &p.expression).ok())
            .collect::<Option<Vec<_>>>()?
            .join(", ");
        Some(Self {
            driver: Range::new(scan)?,
            lookup: Range::new(index)?,
            parameters,
            output,
            projected,
            subject: r.plan_term(None, local, lhs, true).ok()?,
            candidate: r.plan_term(None, sub, &value.expression, true).ok()?,
            key: r.plan_term(None, sub, lookup_key, true).ok()?,
        })
    }

    pub(in super::super) fn render(self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        let (values, sub, c) = singleton::nested(node)?;
        if !c.lateral
            || c.output != JoinOutput::Matches
            || !c.predicates.is_empty()
            || !matches!(values, Node::Values { .. } | Node::ValueRows { .. })
        {
            return None;
        }
        let (outer, inner, c) = singleton::nested(project(sub))?;
        if c.output != JoinOutput::Semi
            || c.predicates.len() != 1
            || c.reuse != InnerReuse::Materialize
            || c.lateral
        {
            return None;
        }
        let Node::BindOuter { input: driver } = outer else {
            return None;
        };
        let Node::Filter { input, predicates } = project(inner) else {
            return None;
        };
        let Node::BindOuter { input: scan } = input.as_ref() else {
            return None;
        };
        let Node::Scan {
            access:
                ScanAccess::Secondary {
                    key: IndexSearch::Outer { slot, .. },
                    ..
                },
            ..
        } = scan.as_ref()
        else {
            return None;
        };
        if predicates.len() != 1 {
            return None;
        }
        let name = self.parameters.get(slot.0)?;
        let mut lookup = vec![
            "Materialize".into(),
            format!("  Output: {}", self.candidate),
        ];
        child(
            &mut lookup,
            vec![
                self.lookup.scan_path(access, scan, true, true)?,
                format!("  Output: {}", self.candidate),
                format!("  Index Cond: ({} = {name})", self.key),
            ],
        );
        let mut semi = vec![
            "Nested Loop Semi Join".into(),
            format!("  Output: {}", self.projected),
            format!("  Join Filter: ({} = {})", self.subject, self.candidate),
        ];
        child(
            &mut semi,
            parameterized::scan(&self.driver, access, driver)?,
        );
        child(&mut semi, lookup);
        let source = vec![
            r#"Values Scan on "*VALUES*""#.into(),
            format!("  Output: {}", self.parameters.join(", ")),
        ];
        Some(scope::join(
            "Nested Loop",
            Some(format!("  Output: {}", self.output)),
            source,
            semi,
        ))
    }
}
