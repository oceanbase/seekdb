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

//! Describe scalar Result probes over a VALUES scan. Projection levels
//! determine whether the derived table is still a separate scan.
use super::*;

pub(in crate::session::explain) struct Labels {
    alias: String,
    output: Vec<String>,
    expression: String,
    filter: String,
    verbose: bool,
}

impl Labels {
    pub(super) fn capture(
        resolver: catalog::Resolver<'_, '_>,
        q: &Query<'_>,
        verbose: bool,
    ) -> Option<Self> {
        let [RangeTableEntry::Derived {
            query: child,
            alias,
            ..
        }] = q.relations.as_slice()
        else {
            return None;
        };
        let [RangeTableEntry::Derived { query: values, .. }] = child.relations.as_slice() else {
            return None;
        };
        let [probe] = child.subqueries.as_slice() else {
            return None;
        };
        let [target] = child.projection.as_slice() else {
            return None;
        };
        if !values.options.values_list
            || !probe.relations.is_empty()
            || probe.projection.len() != 1
            || !matches!(
                target.expression,
                Expr::Subquery {
                    kind: query::SubqueryKind::Scalar,
                    ..
                }
            )
            || !q.projection.iter().all(|t| {
                matches!(&t.expression, Expr::Column(query::ColumnRef::Column(v))
                if v.identity==query::ColumnIdentity::Output(query::OutputOrdinal(0)))
            })
        {
            return None;
        }
        let fields = (1..=values.projection.len() as u64)
            .map(|i| (i, format!("\"*VALUES*\".column{i}")))
            .collect();
        let (expression, filter) = resolver.result_terms(child, probe, &fields).ok()?;
        let output = q
            .projection
            .iter()
            .map(|t| resolver.plan_term(None, q, &t.expression, true).ok())
            .collect::<Option<_>>()?;
        Some(Self {
            alias: quote(String::from_utf8(alias.to_vec()).ok()?),
            output,
            expression,
            filter,
            verbose,
        })
    }

    pub(super) fn render(self, root: &Node) -> Option<Vec<String>> {
        let Node::Projection { input, .. } = root else {
            return None;
        };
        let mut lines = Vec::new();
        let (node, pad) = if let Node::Projection { input, .. } = input.as_ref() {
            lines.push(format!("Subquery Scan on {}", self.alias));
            if self.verbose {
                lines.push(format!("  Output: {}", self.output.join(", ")));
            }
            (input.as_ref(), "      ")
        } else {
            (input.as_ref(), "")
        };
        let Node::ScalarApply { outer, probes } = node else {
            return None;
        };
        if !matches!(**outer, Node::Values { .. }) {
            return None;
        }
        let prefix = if pad.is_empty() { "" } else { "  ->  " };
        lines.push(format!("{prefix}Values Scan on \"*VALUES*\""));
        let mut labels = Vec::new();
        let mut children = Vec::new();
        for (index, p) in probes.iter().enumerate() {
            if !matches!(p.kind, plan::ProbeKind::Scalar) {
                return None;
            }
            let Node::Projection { input, .. } = &p.input else {
                return None;
            };
            let input = match input.as_ref() {
                Node::Filter { input, .. } if !self.filter.is_empty() => input.as_ref(),
                other if self.filter.is_empty() => other,
                _ => return None,
            };
            if !matches!(input, Node::BindOuter { input } if matches!(**input,Node::OneRow))
                && !matches!(input, Node::OneRow)
            {
                return None;
            }
            let kind = if p.independent { "InitPlan" } else { "SubPlan" };
            let name = format!("{kind} expr_{}", index + 1);
            labels.push(if p.independent {
                format!("({name}).col1")
            } else {
                format!("({name})")
            });
            children.push(format!("{pad}  {name}"));
            children.push(format!("{pad}    ->  Result"));
            if self.verbose {
                children.push(format!("{pad}          Output: {}", self.expression));
            }
            if !self.filter.is_empty() {
                children.push(format!("{pad}          One-Time Filter: {}", self.filter));
            }
        }
        if self.verbose {
            lines.push(format!("{pad}  Output: {}", labels.join(", ")));
        }
        lines.extend(children);
        Some(lines)
    }
}
