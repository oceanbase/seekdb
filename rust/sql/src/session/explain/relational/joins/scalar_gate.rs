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

//! Label a correlated scalar scan whose leading test compares parameters
//! before the local cursor opens.
use super::*;
use query::Predicate;

pub(in crate::session::explain) struct Labels {
    outer: Range,
    inner: Range,
    filters: Vec<String>,
    gate: String,
    local: String,
}
impl Labels {
    pub(in super::super) fn capture(r: catalog::Resolver<'_, '_>, q: &Query<'_>) -> Option<Self> {
        let [outer] = q.relations.as_slice() else {
            return None;
        };
        let [sub] = q.subqueries.as_slice() else {
            return None;
        };
        let [inner] = sub.relations.as_slice() else {
            return None;
        };
        if !q
            .projection
            .iter()
            .any(|p| matches!(p.expression, Expr::Subquery { index: 0, .. }))
            || !q
                .filter
                .iter()
                .all(|p| matches!(p, Predicate::NullTest { negated: true, .. }))
        {
            return None;
        }
        let [gate @ Predicate::Compare {
            left: Expr::OuterColumn { levels: 1, .. },
            right: Expr::OuterColumn { levels: 1, .. },
            ..
        }, Predicate::Compare {
            left,
            right,
            operator,
            ..
        }] = sub.filter.as_slice()
        else {
            return None;
        };
        if codegen::key_comparison(*operator) != Some(query::Comparison::Eq) {
            return None;
        }
        let (key, param) = match (left, right) {
            (x @ Expr::Column(_), y @ Expr::OuterColumn { .. })
            | (y @ Expr::OuterColumn { .. }, x @ Expr::Column(_)) => (x, y),
            _ => return None,
        };
        let filters = q
            .filter
            .iter()
            .map(|p| {
                r.plan_term(None, q, &Expr::Predicate(Box::new(p.clone())), false)
                    .ok()
            })
            .collect::<Option<_>>()?;
        Some(Self {
            outer: Range::new(outer)?,
            inner: Range::new(inner)?,
            filters,
            gate: r
                .plan_term(Some(q), sub, &Expr::Predicate(Box::new(gate.clone())), true)
                .ok()?,
            local: format!(
                "({} = {})",
                r.plan_term(Some(q), sub, key, false).ok()?,
                r.plan_term(Some(q), sub, param, true).ok()?
            ),
        })
    }

    pub(in super::super) fn render(self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        let Node::ScalarApply { outer, probes } = node else {
            return None;
        };
        let [probe] = probes.as_slice() else {
            return None;
        };
        if probe.independent || !matches!(probe.kind, plan::ProbeKind::Scalar) {
            return None;
        }
        let driver = match &**outer {
            Node::Filter { input, predicates } if predicates.len() == self.filters.len() => {
                input.as_ref()
            }
            n if self.filters.is_empty() => n,
            _ => return None,
        };
        let base = super::super::base(driver)?;
        let filtered = project(&probe.input);
        let Node::Filter { input, predicates } = filtered else {
            return None;
        };
        let Node::BindOuter { input } = input.as_ref() else {
            return None;
        };
        if predicates.len() != 2
            || filtered.parameter_comparison()?.0
                >= access.binding(base).ok()?.table.codec().columns().len()
        {
            return None;
        }
        let mut lines = vec![self.outer.scan(access, base, false)?];
        if !self.filters.is_empty() {
            lines.push(format!("  Filter: {}", conjunction(&self.filters)))
        }
        lines.push("  SubPlan expr_1".into());
        lines.push("    ->  Result".into());
        lines.push(format!("          One-Time Filter: {}", self.gate));
        lines.push(format!(
            "          ->  {}",
            self.inner.path(access, input, false)?
        ));
        lines.push(format!("                Filter: {}", self.local));
        Some(lines)
    }
}
