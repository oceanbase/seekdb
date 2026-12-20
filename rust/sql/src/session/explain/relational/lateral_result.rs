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

//! Label a lateral scan whose table-free scalar probes read the preceding
//! VALUES input. Only probes with no local dependency are InitPlans.
use super::*;

pub(in crate::session::explain) struct Labels {
    alias: String,
    table: Range,
    filters: Vec<String>,
}

impl Labels {
    pub(super) fn capture(
        resolver: catalog::Resolver<'_, '_>,
        q: &Query<'_>,
        verbose: bool,
    ) -> Option<Self> {
        if verbose || q.filter.is_empty() {
            return None;
        }
        let [RangeTableEntry::Derived { query: values, .. }, RangeTableEntry::Derived {
            query,
            alias,
            lateral: true,
            ..
        }] = q.relations.as_slice()
        else {
            return None;
        };
        let [table] = query.relations.as_slice() else {
            return None;
        };
        if !values.options.values_list || query.subqueries.is_empty() {
            return None;
        }
        let filters = q
            .filter
            .iter()
            .map(|p| {
                resolver
                    .plan_term(None, q, &Expr::Predicate(Box::new(p.clone())), true)
                    .ok()
            })
            .collect::<Option<_>>()?;
        Some(Self {
            alias: quote(String::from_utf8(alias.to_vec()).ok()?),
            table: Range::new(table)?,
            filters,
        })
    }

    pub(super) fn render(self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        let Node::Join {
            outer,
            inner: Inner::Query(child),
            condition,
            method: plan::JoinMethod::NestedLoop { probe: None },
        } = node
        else {
            return None;
        };
        if !matches!(**outer, Node::Values { .. })
            || !matches!(condition.output, plan::JoinOutput::Matches)
            || !condition.lateral
            || !condition.predicates.is_empty()
            || condition.reuse != InnerReuse::Scan
        {
            return None;
        }
        let Node::Filter { input, predicates } = &child.root else {
            return None;
        };
        if predicates.len() != self.filters.len() {
            return None;
        }
        let Node::Projection { input, .. } = input.as_ref() else {
            return None;
        };
        let Node::ScalarApply { outer, probes } = input.as_ref() else {
            return None;
        };
        let Node::BindOuter { input } = outer.as_ref() else {
            return None;
        };
        let scan = self.table.scan(access, base(input)?, false)?;
        let filter = if self.filters.len() == 1 {
            self.filters[0].clone()
        } else {
            format!("({})", self.filters.join(" AND "))
        };
        let mut lines = vec![
            "Nested Loop".into(),
            "  ->  Values Scan on \"*VALUES*\"".into(),
            format!("  ->  Subquery Scan on {}", self.alias),
            format!("        Filter: {filter}"),
            format!("        ->  {scan}"),
        ];
        for (index, probe) in probes.iter().enumerate() {
            if !matches!(probe.kind, plan::ProbeKind::Scalar) {
                return None;
            }
            let Node::Projection { input, .. } = &probe.input else {
                return None;
            };
            if !matches!(input.as_ref(),Node::BindOuter {input} if matches!(**input,Node::OneRow)) {
                return None;
            }
            let kind = if probe.independent {
                "InitPlan"
            } else {
                "SubPlan"
            };
            lines.push(format!("              {kind} expr_{}", index + 1));
            lines.push("                ->  Result".into());
        }
        Some(lines)
    }
}
