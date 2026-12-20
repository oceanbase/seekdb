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

//! Set plans retain branch labels separately from their physical access paths.
use super::{ordered, plan, quote, Access, Node, Query, Range, RangeTableEntry};
use std::collections::BTreeSet;

pub(in super::super) struct Labels {
    targets: Vec<String>,
    filters: Vec<String>,
    source: Source,
}

enum Source {
    Table(Range),
    Values(String),
    Function(String),
    Result,
    Set(Vec<Labels>),
}

impl Labels {
    pub(super) fn capture(resolver: catalog::Resolver<'_, '_>, query: &Query<'_>) -> Option<Self> {
        let query = match query.relations.as_slice() {
            [RangeTableEntry::Derived { query: inner, .. }]
                if query.filter.is_empty()
                    && query
                        .projection
                        .iter()
                        .all(|item| item.expression.contains_aggregate()) =>
            {
                inner
            }
            _ => query,
        };
        let query::SetInput::Compound(_) = &query.set.as_ref()?.input else {
            return None;
        };
        Self::branch(resolver, query, &mut BTreeSet::new())
    }

    fn branch(
        resolver: catalog::Resolver<'_, '_>,
        q: &Query<'_>,
        used: &mut BTreeSet<String>,
    ) -> Option<Self> {
        if let Some(set) = &q.set {
            if let query::SetInput::Compound(branches) = &set.input {
                let children = branches
                    .iter()
                    .map(|branch| Self::branch(resolver, &branch.query, used))
                    .collect::<Option<Vec<_>>>()?;
                return Some(Self {
                    targets: children.first()?.targets.clone(),
                    filters: Vec::new(),
                    source: Source::Set(children),
                });
            }
        }
        let (source, targets, filters) = match q.relations.as_slice() {
            [entry @ RangeTableEntry::Table(table)] => {
                let mut range = Range::new(entry)?;
                range.alias = sql_types::postgres::identifier::unique(&range.alias, used);
                let alias = quote(range.alias.clone());
                let mut term = resolver.plan_renderer(q, table.id, &alias, None).ok()?;
                let targets = q
                    .projection
                    .iter()
                    .map(|item| term(&item.expression).ok())
                    .collect::<Option<_>>()?;
                let filters = q
                    .filter
                    .iter()
                    .map(|p| super::super::filter(resolver, q, &range.alias, p).ok())
                    .collect::<Option<_>>()?;
                (Source::Table(range), targets, filters)
            }
            [RangeTableEntry::Derived { query, .. }]
                if query.options.values_list && q.filter.is_empty() =>
            {
                let name = quote(sql_types::postgres::identifier::unique("*VALUES*", used));
                let targets = q
                    .projection
                    .iter()
                    .map(|item| {
                        let query::Expr::Column(query::ColumnRef::Column(var)) = &item.expression
                        else {
                            return None;
                        };
                        let slot = match var.identity {
                            query::ColumnIdentity::Catalog(id) => id.0 as usize,
                            query::ColumnIdentity::Output(index) => index.0 + 1,
                            _ => return None,
                        };
                        Some(format!("{name}.column{slot}"))
                    })
                    .collect::<Option<_>>()?;
                (Source::Values(name), targets, Vec::new())
            }
            [RangeTableEntry::Generator { argument, alias, name, .. }] if q.filter.is_empty() => {
                let function = match argument {
                    query::Expr::Call { function: super::Function::Sql { oid, .. }, .. } =>
                        resolver.qualified_function_label(*oid).ok()?,
                    _ => quote(String::from_utf8(name.to_vec()).ok()?),
                };
                let base = std::str::from_utf8(alias).ok()?;
                let alias = quote(sql_types::postgres::identifier::unique(base, used));
                let label = if alias == function { function } else { format!("{function} {alias}") };
                let targets = q.projection.iter()
                    .map(|item| resolver.plan_term(None, q, &item.expression, true).ok())
                    .collect::<Option<Vec<_>>>()?;
                (Source::Function(label), targets, Vec::new())
            }
            [] if q.filter.is_empty() => {
                let targets = q
                    .projection
                    .iter()
                    .map(|item| {
                        let term = resolver.plan_term(None, q, &item.expression, false).ok()?;
                        Some(format!("({term})"))
                    })
                    .collect::<Option<_>>()?;
                (Source::Result, targets, Vec::new())
            }
            _ => return None,
        };
        Some(Self {
            source,
            targets,
            filters,
        })
    }

    pub(super) fn render(&self, access: &Access<'_>, root: &Node) -> Option<Vec<String>> {
        let mut lines = Vec::new();
        self.node(access, root, 0, &mut lines)?;
        Some(lines)
    }

    fn node(
        &self,
        access: &Access<'_>,
        mut node: &Node,
        depth: usize,
        lines: &mut Vec<String>,
    ) -> Option<()> {
        let pad = " ".repeat(depth * 6);
        let prefix = if depth == 0 {
            String::new()
        } else {
            format!("{}->  ", " ".repeat(depth * 6 - 4))
        };
        while let Node::Projection { input, .. } = node {
            node = input;
        }
        match node {
            Node::Limit { input, .. } | Node::Page { input, .. } => {
                lines.push(format!("{prefix}Limit"));
                self.node(access, input, depth + 1, lines)
            }
            Node::Sort {
                input,
                keys,
                presorted: 0,
                ..
            } => {
                lines.push(format!("{prefix}Sort"));
                lines.push(format!(
                    "{pad}  Sort Key: {}",
                    ordered::Labels::keys(&self.targets, keys)?
                ));
                self.node(access, input, depth + 1, lines)
            }
            Node::Distinct { input, .. } => {
                lines.push(format!("{prefix}Unique"));
                self.node(access, input, depth + 1, lines)
            }
            Node::Aggregate {
                input,
                input_layout,
                keys,
                sets,
                expressions,
            } => {
                if plan::hash_group_keys(sets, input_layout, expressions) && sets.len() == 1 {
                    lines.push(format!("{prefix}HashAggregate"));
                    if access.settings.is_some_and(|(_, s)| !s.boolean(variables::Key::EnableHashagg)) {
                        lines.push(format!("{pad}  Disabled: true"));
                    }
                    let group = keys
                        .iter()
                        .map(|key| self.targets.get(key.slot.0).map(String::as_str))
                        .collect::<Option<Vec<_>>>()?;
                    lines.push(format!("{pad}  Group Key: {}", group.join(", ")));
                } else if keys.is_empty() && sets.is_empty() {
                    lines.push(format!("{prefix}Aggregate"));
                } else {
                    return None;
                }
                self.node(access, input, depth + 1, lines)
            }
            Node::SetOp {
                input,
                operator,
                hashed,
                ..
            } => {
                let Source::Set(branches) = &self.source else {
                    return None;
                };
                let [left, right] = branches.as_slice() else {
                    return None;
                };
                let (a, b) = match (&**input, hashed) {
                    (Node::Append { children }, true) => {
                        use sql_types::query::SetOperator;
                        let [build, probe] = children.as_slice() else {
                            return None;
                        };
                        match operator {
                            SetOperator::Intersect | SetOperator::IntersectAll => (build, probe),
                            _ => (probe, build),
                        }
                    }
                    (Node::MergeAppend { children, .. }, false) => (&children[0], &children[1]),
                    _ => return None,
                };
                let strategy = if *hashed { "HashSetOp" } else { "SetOp" };
                lines.push(format!("{prefix}{strategy} {}", operator.command()));
                left.node(access, a, depth + 1, lines)?;
                right.node(access, b, depth + 1, lines)
            }
            Node::Append { .. } | Node::MergeAppend { .. } => {
                let Source::Set(branches) = &self.source else {
                    return None;
                };
                let children: &[Node] = match node {
                    Node::Append { children } => {
                        lines.push(format!("{prefix}Append"));
                        children
                    }
                    Node::MergeAppend { children, keys, .. } => {
                        lines.push(format!("{prefix}Merge Append"));
                        lines.push(format!(
                            "{pad}  Sort Key: {}",
                            ordered::Labels::keys(&self.targets, keys)?
                        ));
                        children.as_slice()
                    }
                    _ => return None,
                };
                if children.len() != branches.len() {
                    return None;
                }
                for (child, labels) in children.iter().zip(branches) {
                    labels.node(access, child, depth + 1, lines)?;
                }
                Some(())
            }
            Node::FunctionScan { input: None, .. } => {
                let Source::Function(label) = &self.source else { return None };
                lines.push(format!("{prefix}Function Scan on {label}"));
                Some(())
            }
            Node::Values { .. } => {
                let Source::Values(name) = &self.source else {
                    return None;
                };
                lines.push(format!("{prefix}Values Scan on {name}"));
                Some(())
            }
            Node::OneRow if matches!(self.source, Source::Result) => {
                lines.push(format!("{prefix}Result"));
                Some(())
            }
            Node::Filter { .. } | Node::Scan { .. } => {
                let Source::Table(range) = &self.source else {
                    return None;
                };
                let (scan, count) = match node {
                    Node::Filter { input, predicates } => (&**input, predicates.len()),
                    _ => (node, 0),
                };
                if count != self.filters.len() {
                    return None;
                }
                lines.push(format!("{prefix}{}", range.path(access, scan, false)?));
                if count > 0 {
                    let filter = self.filters.join(" AND ");
                    let filter = if count == 1 {
                        filter
                    } else {
                        format!("({filter})")
                    };
                    lines.push(format!("{pad}  Filter: {filter}"));
                }
                Some(())
            }
            _ => None,
        }
    }
}
