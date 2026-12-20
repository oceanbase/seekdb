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

//! Label a correlated existence filter applied to completed hash groups.
use super::{plan, quote, Access, Expr, Node, Predicate, Query, Range};

pub(in super::super) struct Labels {
    outer: Range,
    inner: Range,
    targets: Vec<String>,
    keys: Vec<String>,
    fields: Vec<String>,
    conditions: Vec<String>,
    negated: bool,
    verbose: bool,
}

impl Labels {
    pub(super) fn capture(
        resolver: catalog::Resolver<'_, '_>,
        q: &Query<'_>,
        verbose: bool,
    ) -> Option<Self> {
        let [Predicate::Exists {
            query: Expr::Subquery { index, .. },
            negated,
        }] = q.having.as_slice()
        else {
            return None;
        };
        let [outer] = q.relations.as_slice() else {
            return None;
        };
        let child = q.subqueries.get(*index)?;
        let [inner] = child.relations.as_slice() else {
            return None;
        };
        let source = Range::new(outer)?;
        let term = |e: &Expr| resolver.plan_term(None, q, e, true).ok();
        let keys = q
            .grouping
            .as_ref()?
            .keys
            .iter()
            .map(|k| match &k.expression {
                Expr::OutputRef { index, .. } => term(&q.projection.get(index.0)?.expression),
                e => term(e),
            })
            .collect::<Option<Vec<_>>>()?;
        let targets = q
            .projection
            .iter()
            .map(|t| term(&t.expression))
            .collect::<Option<_>>()?;
        let fields = resolver
            .plan_attributes(outer.named_table()?.id)
            .ok()?
            .into_iter()
            .map(|name| format!("{}.{}", quote(source.alias.clone()), name))
            .collect();
        let conditions = child
            .filter
            .iter()
            .map(|p| {
                resolver
                    .plan_term(Some(q), child, &Expr::Predicate(Box::new(p.clone())), true)
                    .ok()
            })
            .collect::<Option<_>>()?;
        Some(Self {
            outer: source,
            inner: Range::new(inner)?,
            targets,
            keys,
            fields,
            conditions,
            negated: *negated,
            verbose,
        })
    }

    pub(super) fn render(self, access: &Access<'_>, root: &Node) -> Option<Vec<String>> {
        let Node::Filter { input, predicates } = root else {
            return None;
        };
        let Node::ScalarApply { outer, probes } = input.as_ref() else {
            return None;
        };
        let [probe] = probes.as_slice() else {
            return None;
        };
        if predicates.len() != 1
            || !matches!(probe.kind, plan::ProbeKind::Exists)
            || probe.independent
        {
            return None;
        }
        let Node::Aggregate {
            input,
            hashed: true,
            sets,
            keys,
            ..
        } = outer.as_ref()
        else {
            return None;
        };
        if !sets.is_empty() || keys.len() != self.keys.len() || keys.is_empty() {
            return None;
        }
        let scan = self.outer.scan(access, super::base(input)?, self.verbose)?;
        let mut inner = &probe.input;
        while let Node::Projection { input, .. } = inner {
            inner = input;
        }
        let Node::Filter { input, predicates } = inner else {
            return None;
        };
        if predicates.len() != self.conditions.len() {
            return None;
        }
        let Node::BindOuter { input } = input.as_ref() else {
            return None;
        };
        let child = self.inner.scan(access, super::base(input)?, self.verbose)?;
        let mut lines = vec!["HashAggregate".into()];
        if self.verbose {
            lines.push(format!("  Output: {}", self.targets.join(", ")));
        }
        lines.push(format!("  Group Key: {}", self.keys.join(", ")));
        let test = "EXISTS(SubPlan exists_1)";
        let filter = if self.negated {
            format!("(NOT {test})")
        } else {
            test.into()
        };
        lines.push(format!("  Filter: {filter}"));
        lines.push(format!("  ->  {scan}"));
        if self.verbose {
            lines.push(format!("        Output: {}", self.fields.join(", ")));
        }
        lines.push("  SubPlan exists_1".into());
        lines.push(format!("    ->  {child}"));
        let condition = match self.conditions.as_slice() {
            [only] => only.clone(),
            many => format!("({})", many.join(" AND ")),
        };
        lines.push(format!("          Filter: {condition}"));
        Some(lines)
    }
}
