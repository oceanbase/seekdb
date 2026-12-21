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

//! Describe the seed, recursive step and consumer with the same binding
//! scopes used by the iterative executor. No term is evaluated by EXPLAIN.
use super::{columns, relational::Node, select, system_view, Access, Parameters, QueryRows};
use crate::session::write::cte::walk_definitions;
use crate::QuerySource;
use executor::plan::{Inner, JoinMethod};
use query::Query;
use sql_types::postgres::identifier::quote;

pub(super) mod ordinary;
mod traversal;

struct Path {
    name: String,
    output: Vec<String>,
    filter: Option<(&'static str, String)>,
    definitions: Vec<(String, Path)>,
    inputs: Vec<Path>,
}
impl Path {
    fn new(name: String, output: Vec<String>) -> Self {
        Self {
            name,
            output,
            filter: None,
            definitions: vec![],
            inputs: vec![],
        }
    }
    fn render(self, lines: &mut Vec<String>, prefix: &str, verbose: bool) {
        lines.push(format!("{prefix}{}", self.name));
        let pad = " ".repeat(prefix.len() + 2);
        if verbose && !self.output.is_empty() {
            lines.push(format!("{pad}Output: {}", self.output.join(", ")));
        }
        if let Some((kind, condition)) = self.filter {
            lines.push(format!("{pad}{kind}: {condition}"));
        }
        for (name, definition) in self.definitions {
            lines.push(format!("{pad}CTE {name}"));
            definition.render(lines, &format!("{pad}  ->  "), verbose);
        }
        for child in self.inputs {
            child.render(lines, &format!("{pad}->  "), verbose);
        }
    }
}

fn bare(mut node: &Node) -> &Node {
    while let Node::Projection { input, .. } | Node::Filter { input, .. } = node {
        node = input;
    }
    node
}

fn ident(bytes: &[u8]) -> Option<String> {
    Some(quote(std::str::from_utf8(bytes).ok()?.to_owned()))
}

struct Source {
    slot: usize,
    alias: String,
    columns: Vec<String>,
    scan: Path,
}

fn source(
    access: &Access<'_>,
    slot: usize,
    alias: &[u8],
    working: Option<&[u8]>,
) -> Option<Source> {
    let entry = access.common.get(slot)?;
    let work = working == Some(entry.name.as_slice());
    let mut visible = alias.to_vec();
    if work && alias == entry.name {
        visible.extend_from_slice(b"_1");
    }
    let alias = ident(&visible)?;
    let name = ident(&entry.name)?;
    let method = if work { "WorkTable Scan" } else { "CTE Scan" };
    let mut label = format!("{method} on {name}");
    if alias != name {
        label.push(' ');
        label.push_str(&alias);
    }
    let columns = entry
        .columns
        .iter()
        .map(|c| ident(&c.name))
        .collect::<Option<Vec<_>>>()?;
    let output = columns.iter().map(|c| format!("{alias}.{c}")).collect();
    Some(Source {
        slot,
        alias,
        columns,
        scan: Path::new(label, output),
    })
}

// Only retain names and terms across planning. The compiled nodes decide
// which scans ran, including which references share a materialization.
struct Labels {
    sources: Vec<Source>,
    output: Vec<String>,
    filters: String,
    width: usize,
}

impl Labels {
    fn capture(
        access: &Access<'_>,
        q: &Query<'_>,
        work: Option<&[u8]>,
        verbose: bool,
    ) -> Option<Self> {
        let resolver = access.resolver().ok()?;
        let mut sources = Vec::new();
        for entry in &q.relations {
            let base = if let query::RangeTableEntry::CommonTable { reference, .. } = entry {
                let inner = &q.common_tables.get(reference.index)?.query;
                let [base] = inner.relations.as_slice() else {
                    return None;
                };
                if !inner.filter.is_empty() || !inner.projection.iter().enumerate().all(|(i,t)|{
                    matches!(&t.expression,query::Expr::Column(query::ColumnRef::Column(v)) if v.catalog_id().is_some_and(|id|id.0==i as u64+1))
                }) {return None;}
                base
            } else {
                entry
            };
            let table = base.named_table()?;
            let slot = access
                .common
                .iter()
                .position(|entry| entry.name == table.name)?;
            sources.push(source(access, slot, base.visible_name(), work)?);
        }
        let width = q.projection.len();
        let mut output = vec![];
        let mut filters = String::new();
        if let Some(left) = sources.first() {
            if sources.iter().any(|source| source.slot != left.slot) {
                return None;
            }
            if let Some(query::Source::Join { conditions, .. }) = q.sources.single_root() {
                if !conditions.is_empty() {
                    return None;
                }
            }
            for target in &q.projection {
                let (term, test) = resolver
                    .scan_terms(
                        &[],
                        q,
                        &target.expression,
                        (verbose || sources.len() > 1).then_some(left.alias.as_str()),
                        &left.columns,
                    )
                    .ok()?;
                output.push(term);
                filters = test;
            }
        } else if !q.options.values_list {
            if !q.filter.is_empty() {
                return None;
            }
            output = q
                .projection
                .iter()
                .map(|t| resolver.plan_term(None, q, &t.expression, true).ok())
                .collect::<Option<_>>()?;
        }
        Some(Self {
            sources,
            output,
            filters,
            width,
        })
    }

    fn render(mut self, node: &Node) -> Option<Path> {
        if let Node::Limit { input, .. } = node {
            let mut limit = Path::new("Limit".into(), self.output.clone());
            limit.inputs.push(self.render(input)?);
            return Some(limit);
        }
        if let Node::Sort { input, keys, presorted: 0, .. } = bare(node) {
            let mut sort = Path::new("Sort".into(), self.output.clone());
            let order = keys.iter().map(|key| {
                let mut name = self.output.get(key.slot.0)?.clone();
                if key.descending { name.push_str(" DESC"); }
                if key.nulls_first != key.descending {
                    name.push_str(if key.nulls_first { " NULLS FIRST" } else { " NULLS LAST" });
                }
                Some(name)
            }).collect::<Option<Vec<_>>>()?;
            sort.filter = Some(("Sort Key", order.join(", ")));
            sort.inputs.push(self.render(input)?);
            return Some(sort);
        }
        let mut path = match bare(node) {
            Node::Values { .. } if self.sources.is_empty() => {
                let alias = r#""*VALUES*""#;
                let output = (1..=self.width)
                    .map(|i| format!("{alias}.column{i}"))
                    .collect();
                Path::new(format!("Values Scan on {alias}"), output)
            }
            Node::OneRow if self.sources.is_empty() => Path::new("Result".into(), self.output),
            Node::Scan { table, .. } if self.sources.len() == 1 => {
                let mut source = self.sources.pop()?;
                if source.slot != table.common_slot()? {
                    return None;
                }
                source.scan.output = self.output;
                source.scan
            }
            Node::Join {
                outer,
                inner: Inner::Table(rhs),
                method: JoinMethod::NestedLoop { probe: None },
                ..
            } if self.sources.len() == 2 => {
                let Node::Scan { table, .. } = bare(outer) else {
                    return None;
                };
                if self.sources[0].slot != table.common_slot()?
                    || self.sources[1].slot != rhs.common_slot()?
                {
                    return None;
                }
                let mut join = Path::new("Nested Loop".into(), self.output);
                join.inputs = self.sources.into_iter().map(|s| s.scan).collect();
                join
            }
            _ => return None,
        };
        if !self.filters.is_empty() {
            let kind = if path.inputs.is_empty() {
                "Filter"
            } else {
                "Join Filter"
            };
            path.filter = Some((kind, self.filters));
        }
        Some(path)
    }
}

fn plan(
    access: &Access<'_>,
    part: QuerySource<'_>,
    types: Parameters<'_>,
    work: Option<&[u8]>,
    verbose: bool,
) -> error::Result<(Vec<crate::SelectColumn>, Path)> {
    let resolver = access.resolver()?;
    let analyzed = select::analyze_select(
        resolver,
        b"",
        part,
        select::SelectPurpose::Execute(types),
        || Ok(access),
    )?;
    let labels = Labels::capture(access, &analyzed.query, work, verbose)
        .ok_or_else(sql_error::unsupported)?;
    let compiled = analyzed.plan(resolver)?;
    let path = labels
        .render(compiled.root())
        .ok_or_else(sql_error::unsupported)?;
    Ok((compiled.columns().to_vec(), path))
}

pub(super) fn describe(
    access: &Access<'_>,
    query: QuerySource<'_>,
    types: Parameters<'_>,
    verbose: bool,
) -> error::Result<Option<QueryRows>> {
    let mut definitions = query.node.with_clause().definitions();
    if definitions.len() != 1 {
        return Ok(None);
    }
    let Some(def) = definitions.next() else {
        return Ok(None);
    };
    let Some((anchor, step)) = binding::recursive_terms(&def, query.settings.binding(b"", false))?
    else {
        return Ok(None);
    };
    let name = def.name.as_text();
    let nested = step
        .with_clause()
        .definitions()
        .map(|d| ident(d.name.as_text()))
        .collect::<Option<Vec<_>>>()
        .ok_or_else(sql_error::unsupported)?;
    let mut paths = vec![];
    let mut traversal = traversal::Description::default();
    let common = walk_definitions(
        access,
        query,
        types,
        executor::ExecContext::default(),
        &[],
        |scope, part| {
            let (columns, path) = if def.search.is_some() || def.cycle.is_some() {
                if def.cycle.and_then(|c| c.values).is_some_and(|v| std::ptr::eq(v, part.node)) {
                    return Ok((crate::session::compile_read(scope, part, types)?.columns().to_vec(), vec![]));
                }
                traversal.plan(&def, scope, part, types, verbose, std::ptr::eq(anchor, part.node))?
            } else {
                plan(scope, part, types, Some(name), verbose)?
            };
            paths.push(path);
            Ok((columns, vec![]))
        },
    )?;
    let mut term = paths.pop().ok_or_else(sql_error::unsupported)?;
    let mut parts = paths.into_iter();
    let seed = parts.next().ok_or_else(sql_error::unsupported)?;
    if parts.len() != 0 && parts.len() != nested.len() {
        return Err(sql_error::unsupported());
    }
    term.definitions.extend(nested.into_iter().zip(parts));
    let mut union = Path::new("Recursive Union".into(), vec![]);
    union.inputs = vec![seed, term];
    let body = query.node.without_with_clause();
    let (_, mut consumer) = plan(
        &access.with_common(&common),
        QuerySource {
            node: &body,
            ..query
        },
        types,
        None,
        verbose,
    )?;
    consumer
        .definitions
        .push((ident(name).ok_or_else(sql_error::unsupported)?, union));
    let mut lines = vec![];
    consumer.render(&mut lines, "", verbose);
    Ok(Some((
        columns(),
        lines
            .into_iter()
            .map(|line| vec![system_view::text(line)])
            .collect(),
    )))
}
