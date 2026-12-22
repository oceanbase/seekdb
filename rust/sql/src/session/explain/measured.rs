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

//! Render a sorted projection from its physical plan and per-node counters.
use super::{
    relational::{Node, Range},
    *,
};
use executor::{
    plan::{PrimaryKeySelection, PrimaryScan, ScanAccess},
    PlanMetrics,
};
use query::{Query, RangeTableEntry};
use sql_types::postgres::identifier::quote;

pub(in crate::session) fn analyze_text(
    access: &Access<'_>,
    source: crate::QuerySource<'_>,
    types: Parameters<'_>,
    analysis: &mut Analysis<'_>,
) -> error::Result<QueryRows> {
    let resolver = access.resolver()?;
    let analyzed = select::analyze_select(
        resolver,
        b"",
        source,
        select::SelectPurpose::Execute(types),
        || Ok(access),
    )?;
    let labels = Ordered::capture(resolver, &analyzed.query);
    let mut origins = super::physical::Origins::default();
    let plan = select::plan_with_scans(
        resolver,
        analyzed,
        select::ScanParameters::Execute(analysis.values),
        Some(&mut |scan| origins.capture(scan)),
        |_| Ok(()),
    )?;
    let description = super::physical::Description::build(access, &plan, &origins, false);
    // Pick a complete renderer before executing volatile expressions.
    let metrics = PlanMetrics::default();
    let lines = if let Some(mut description) = description {
        analysis.run(access, &plan, &metrics, false)?;
        description.attach(&metrics);
        description.text()
    } else {
        let labels = labels.ok_or_else(sql_error::unsupported)?;
        labels.render(access, plan.root(), None).ok_or_else(sql_error::unsupported)?;
        analysis.run(access, &plan, &metrics, false)?;
        labels.render(access, plan.root(), Some(&metrics)).ok_or_else(sql_error::invalid_row)?
    };
    Ok((
        columns(),
        lines
            .into_iter()
            .map(|s| vec![system_view::text(s)])
            .collect(),
    ))
}

pub(super) struct Ordered {
    derived: Option<String>,
    width: usize,
    range: Range,
    keys: Vec<String>,
}

fn projections(mut node: &Node) -> &Node {
    while let Node::Projection { input, .. } = node {
        node = input;
    }
    node
}

impl Ordered {
    pub(super) fn sort_keys(
        resolver: catalog::Resolver<'_, '_>, q: &Query<'_>, qualify: bool,
    ) -> Option<Vec<String>> {
        let mut keys = Vec::new();
        for key in &q.order {
            let expr = match &key.expression {
                Expr::OutputRef { index, .. } => &q.projection.get(index.0)?.expression,
                expr => expr,
            };
            let mut label = resolver.plan_term(None, q, expr, qualify).ok()?;
            if key.descending {
                label.push_str(" DESC");
            }
            if key.descending != key.nulls_first {
                label.push_str(if key.nulls_first {
                    " NULLS FIRST"
                } else {
                    " NULLS LAST"
                });
            }
            keys.push(label);
        }
        Some(keys)
    }

    pub(super) fn capture(resolver: catalog::Resolver<'_, '_>, query: &Query<'_>) -> Option<Self> {
        let (q, derived) = match query.relations.as_slice() {
            [entry @ RangeTableEntry::Derived { query: inner, .. }]
                if query.order.is_empty() && query.filter.is_empty() =>
            {
                (
                    inner.as_ref(),
                    Some(quote(
                        std::str::from_utf8(entry.visible_name()).ok()?.to_owned(),
                    )),
                )
            }
            _ => (query, None),
        };
        let [table] = q.relations.as_slice() else {
            return None;
        };
        if q.order.is_empty() || q.grouping.is_some() || !q.filter.is_empty() || q.options.distinct
        {
            return None;
        }
        let keys = Self::sort_keys(resolver, q, derived.is_some())?;
        Some(Self {
            derived,
            width: q.projection.len(),
            range: Range::new(table)?,
            keys,
        })
    }

    pub(super) fn render(
        &self,
        access: &Access<'_>,
        mut node: &Node,
        metrics: Option<&PlanMetrics>,
    ) -> Option<Vec<String>> {
        let mut lines = Vec::new();
        let mut pad = String::new();
        let mut emit = |title: &str, node: &Node, lines: &mut Vec<String>| {
            let stats = match metrics {
                None => String::new(),
                Some(m) => match m.get(node) {
                    Some(s) if s.loops > 0 => format!(
                        " (actual rows={:.2} loops={})",
                        s.rows as f64 / s.loops as f64,
                        s.loops
                    ),
                    _ => " (never executed)".to_owned(),
                },
            };
            if !lines.is_empty() {
                pad.push_str("      ");
            }
            let prefix = if pad.is_empty() {
                String::new()
            } else {
                format!("{}  ->  ", &pad[..pad.len() - 6])
            };
            lines.push(format!("{prefix}{title}{stats}"));
            format!("{pad}  ")
        };
        if matches!(projections(node), Node::Limit { .. } | Node::Page { .. }) {
            node = projections(node);
        }
        if let Node::Limit { input, .. } | Node::Page { input, .. } = node {
            emit("Limit", node, &mut lines);
            node = input;
        }
        let sorted = projections(node);
        let Node::Sort {
            input,
            keys,
            presorted: 0,
            window_order: false,
            input_layout,
        } = sorted
        else {
            return None;
        };
        if keys.len() != self.keys.len() {
            return None;
        }
        // A subquery which drops hidden ORDER BY columns has a real
        // projection above the sort. Trivial forwarding needs no label.
        if let Some(alias) = self
            .derived
            .as_ref()
            .filter(|_| input_layout.len() > self.width)
        {
            if !matches!(node, Node::Projection { .. }) {
                return None;
            }
            emit(&format!("Subquery Scan on {alias}"), node, &mut lines);
        }
        let detail = emit("Sort", sorted, &mut lines);
        lines.push(format!("{detail}Sort Key: {}", self.keys.join(", ")));
        if let Some(stats) = metrics.and_then(|m| m.get(sorted)).and_then(|s| s.sort) {
            let method = if stats.bounded {
                "top-N heapsort"
            } else {
                "heapsort"
            };
            let space = stats.bytes.div_ceil(1024);
            let storage = if stats.spilled { " (spilled)" } else { "" };
            lines.push(format!(
                "{detail}Sort Method: {method}  Memory: {space}kB{storage}"
            ));
        }
        let base = projections(input);
        let Node::Scan {
            table,
            access: ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Full)),
        } = base
        else {
            return None;
        };
        emit(&self.range.scan(access, table, false)?, base, &mut lines);
        Some(lines)
    }
}
