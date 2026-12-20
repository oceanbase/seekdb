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


//! Describe the physical input of ordered pages and set projections.
use super::{ordered, Access, Expr, Node, Query, Range, quote};
use executor::plan::{Projection, ProjectionItem};

pub(in super::super) struct Labels {
    range: Option<Range>,
    targets: Vec<String>,
    computed: Vec<String>,
    forwarded: Vec<String>,
    qualified: Vec<String>,
    attributes: Vec<String>,
}

impl Labels {
    pub(in super::super) fn capture(resolver: catalog::Resolver<'_, '_>, q: &Query<'_>) -> Option<Self> {
        if q.options.distinct || !q.filter.is_empty() || !q.having.is_empty()
            || (q.limit.is_none() && !q.projection.iter().any(|t| t.expression.returns_set()))
        {
            return None;
        }
        let (range, attributes) = match q.relations.as_slice() {
            [] => (None, Vec::new()),
            [entry] => (Some(Range::new(entry)?), resolver.plan_attributes(entry.named_table()?.id).ok()?),
            _ => return None,
        };
        let mut expressions: Vec<_> = q.projection.iter().map(|t| &t.expression).collect();
        for key in &q.order {
            if !matches!(key.expression, Expr::OutputRef { .. }) && !expressions.contains(&&key.expression) {
                expressions.push(&key.expression);
            }
        }
        let mut targets = Vec::new();
        let mut computed = Vec::new();
        let mut forwarded = Vec::new();
        let mut qualified = Vec::new();
        for (slot, e) in expressions.into_iter().enumerate() {
            let term = resolver.plan_term(None, q, e, false).ok()?;
            let name = if matches!(e, Expr::Column(_)) { term.clone() } else { format!("({term})") };
            let qualified_term = resolver.plan_term(None, q, e, true).ok()?;
            let key = if matches!(e, Expr::Column(_)) { qualified_term } else { format!("({qualified_term})") };
            targets.push(if slot < q.projection.len() { term.clone() } else { name.clone() });
            computed.push(term);
            forwarded.push(name);
            qualified.push(key);
        }
        Some(Self { range, targets, computed, forwarded, qualified, attributes })
    }

    // A projection under Sort can include typed placeholders for targets
    // evaluated above it. Look up actual forwarded slots on the scan.
    fn inputs(&self, access: &Access<'_>, node: &Node) -> Option<Vec<Option<String>>> {
        let Node::Projection { input, expressions: Projection::Expressions { items, .. } } = node else {
            return None;
        };
        let Node::Scan { table, .. } = &**input else { return None };
        let binding = access.binding(table).ok()?;
        let (_, leaf) = binding.leaves().next()?;
        let columns = leaf.codec().columns();
        items.iter().enumerate().map(|(i, item)| match item {
            ProjectionItem::Forward(slot) => Some(Some(quote(String::from_utf8(columns.get(slot.0)?.name.clone()).ok()?))),
            ProjectionItem::Constant(value) if value.is_null() => Some(None),
            ProjectionItem::Compute { .. } => Some(Some(self.computed.get(i)?.clone())),
            _ => None,
        }).collect()
    }

    pub(in super::super) fn render(&self, access: &Access<'_>, mut node: &Node) -> Option<Vec<String>> {
        let mut lines = Vec::new();
        let mut width = 0;
        let mut output = self.targets.clone();
        loop {
            let prefix = if width == 0 { String::new() } else { format!("{}->  ", " ".repeat(width)) };
            let mut detail = None;
            let mut scan_output = None;
            let name = match node {
                Node::Projection { input, expressions: Projection::Prefix(_) } => {
                    node = input;
                    continue;
                }
                Node::Limit { .. } | Node::Page { .. } => {
                    output = self.forwarded.clone();
                    "Limit".into()
                }
                Node::Projection { input, .. } if matches!(**input, Node::Sort { .. }) => {
                    output = self.targets.clone();
                    "Result".into()
                }
                Node::Projection { input, .. } => {
                    node = input;
                    continue;
                }
                Node::ProjectSet { .. } => {
                    output = self.targets.clone();
                    "ProjectSet".into()
                }
                Node::Aggregate { input, keys, sets, .. } if !keys.is_empty() && sets.is_empty() => {
                    let fields = self.inputs(access, input)?;
                    let alias = quote(self.range.as_ref()?.alias.clone());
                    let group = keys.iter().map(|key| Some(format!("{alias}.{}", fields.get(key.slot.0)?.as_ref()?)))
                        .collect::<Option<Vec<_>>>()?;
                    detail = Some(format!("Group Key: {}", group.join(", ")));
                    output = self.targets.clone();
                    "GroupAggregate".into()
                }
                Node::Sort { input, keys, presorted: 0, .. } => {
                    let names = if matches!(**input, Node::ProjectSet { .. }) {
                        output = self.forwarded.clone();
                        self.forwarded.clone()
                    } else {
                        let fields = self.inputs(access, input)?;
                        output = fields.iter().enumerate().filter_map(|(i, field)| {
                            field.as_ref().map(|label| self.forwarded.get(i).unwrap_or(label).clone())
                        }).collect();
                        scan_output = Some(fields.into_iter().flatten().collect());
                        self.qualified.clone()
                    };
                    detail = Some(format!("Sort Key: {}", ordered::Labels::keys(&names, keys)?));
                    "Sort".into()
                }
                Node::Scan { .. } => self.range.as_ref()?.path(access, node, true)?,
                Node::OneRow => {
                    output.clear();
                    "Result".into()
                }
                _ => return None,
            };
            lines.push(format!("{prefix}{name}"));
            width = prefix.len() + 2;
            let indent = " ".repeat(width);
            if !output.is_empty() {
                lines.push(format!("{indent}Output: {}", output.join(", ")));
            }
            if let Some(text) = detail { lines.push(format!("{indent}{text}")); }
            match node {
                Node::Sort { .. } if scan_output.is_some() => output = scan_output?,
                Node::Limit { .. } | Node::Page { .. } => output = self.targets.clone(),
                Node::ProjectSet { input, .. } if matches!(**input, Node::Scan { .. }) => {
                    output = self.attributes.clone();
                }
                Node::Aggregate { input, .. } => {
                    output.clear();
                    for field in self.inputs(access, input)?.into_iter().flatten() {
                        if !output.contains(&field) { output.push(field); }
                    }
                }
                Node::Scan { .. } | Node::OneRow => return Some(lines),
                _ => {}
            }
            node = node.unary_input()?;
        }
    }
}
