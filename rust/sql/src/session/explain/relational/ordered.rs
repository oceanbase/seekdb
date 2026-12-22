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


//! Label unary ordering paths using their physical slots and input scan.
use super::{Access, Expr, Node, Query, Range, quote};
use executor::plan::{IndexSearch, PrimaryKeySelection, PrimaryScan, ScanAccess, SortKey};

// The executor binds parameterized probes to tuple keys before it opens
// the reader. A nonempty HeapFetch can still request only index values.
pub(in super::super) fn index_kind(key: &IndexSearch) -> &'static str {
    use executor::plan::HeapFetch;
    match key {
        IndexSearch::Tuple(t) if t.bitmap => "Bitmap Heap Scan",
        IndexSearch::Tuple(t) => match t.heap {
            None | Some(HeapFetch::Member { covered: true, .. }
                | HeapFetch::CoveredPrefix | HeapFetch::CoveredBackward) => "Index Only Scan",
            Some(_) => "Index Scan",
        },
        IndexSearch::OuterBitmap(_) | IndexSearch::OuterBitmapKeys(_) => "Bitmap Heap Scan",
        IndexSearch::Endpoint(_) | IndexSearch::OuterRange { .. } | IndexSearch::OuterAny(_)
        | IndexSearch::Outer { covered: true, .. }
        | IndexSearch::OuterTuple { covered: true, .. } => "Index Only Scan",
        IndexSearch::Outer { covered: false, .. } | IndexSearch::OuterTuple { covered: false, .. }
        | IndexSearch::OuterCoalesce(_) | IndexSearch::OuterSigned { .. }
        | IndexSearch::Point(_) | IndexSearch::SignedRange { .. } => "Index Scan",
    }
}

pub(in super::super) struct Labels {
    range: Range,
    targets: Vec<String>,
    derived: Option<(String, Vec<String>)>,
    conditions: Vec<String>,
}

impl Range {
    pub(super) fn parameter_path(
        &self, access: &Access<'_>, node: &Node, outer: &Range, input: &catalog::Relation,
    ) -> Option<(String, String)> {
        let Node::Scan {
            table, access: ScanAccess::Secondary { index, key: IndexSearch::Outer { slot, position, covered } },
        } = node else { return None };
        let relation = self.relation(access, table, false)?;
        let binding = access.binding(table).ok()?;
        let (_, leaf) = binding.leaves().next()?;
        let index = leaf.logical_indexes().find(|i| i.oid == *index)?;
        let name = quote(String::from_utf8(index.name.to_vec()).ok()?);
        let key = access.resolver().ok()?.index_definition(index.oid, i64::try_from(*position).ok()? + 1, true).ok()??;
        let field = quote(String::from_utf8(input.codec().columns().get(slot.0)?.name.clone()).ok()?);
        let alias = quote(outer.alias.clone());
        let scan = if *covered { "Index Only Scan" } else { "Index Scan" };
        Some((format!("{scan} using {name} on {relation}"), format!("({key} = {alias}.{field})")))
    }

    pub(super) fn path(&self, access: &Access<'_>, node: &Node, verbose: bool) -> Option<String> {
        self.scan_path(access, node, verbose, false)
    }

    pub(super) fn scan_path(&self, access: &Access<'_>, node: &Node, verbose: bool, equality: bool) -> Option<String> {
        let Node::Scan { table, access: path } = node else { return None };
        let relation = self.relation(access, table, verbose)?;
        let name = match path {
            ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Full)) => format!("Seq Scan on {relation}"),
            ScanAccess::Secondary { index, key }
                if matches!(key, IndexSearch::Tuple(t) if t.bound.len() == usize::from(equality) && !t.bitmap)
                    || matches!(key, IndexSearch::Outer { .. } | IndexSearch::OuterRange { .. } | IndexSearch::OuterAny(_) | IndexSearch::OuterCoalesce(_) | IndexSearch::OuterTuple { .. } | IndexSearch::Point(_) | IndexSearch::SignedRange { .. }) => {
                let binding = access.binding(table).ok()?;
                let (_, leaf) = binding.leaves().next()?;
                let index = leaf.logical_indexes().find(|i| i.oid == *index)?;
                let name = quote(String::from_utf8(index.name.to_vec()).ok()?);
                let method = index_kind(key);
                let direction = if matches!(key, IndexSearch::Tuple(t)
                    if matches!(t.heap, Some(executor::plan::HeapFetch::CoveredBackward))) {
                    " Backward"
                } else { "" };
                format!("{method}{direction} using {name} on {relation}")
            }
            _ => return None,
        };
        Some(name)
    }
}

impl Labels {
    pub(super) fn capture(resolver: catalog::Resolver<'_, '_>, query: &Query<'_>) -> Option<Self> {
        if !query.options.distinct || query.projection.iter().any(|t|t.expression.contains_aggregate()) { return None; }
        let [entry] = query.relations.as_slice() else { return None };
        let (range, derived) = match entry {
            query::RangeTableEntry::Derived { query: child, alias, .. }
                if query.filter.is_empty() && child.filter.is_empty() => {
                let [source] = child.relations.as_slice() else { return None };
                let inner = child.projection.iter().map(|item|
                    resolver.plan_term(None, child, &item.expression, true).ok()
                ).collect::<Option<_>>()?;
                let name = quote(String::from_utf8(alias.to_vec()).ok()?);
                (Range::new(source)?, Some((name, inner)))
            }
            _ => (Range::new(entry)?, None),
        };
        let mut expressions = query.projection.iter().map(|item| &item.expression).collect::<Vec<_>>();
        for key in &query.order {
            if !matches!(key.expression, Expr::OutputRef { .. }) && !expressions.contains(&&key.expression) {
                expressions.push(&key.expression);
            }
        }
        let targets = expressions.into_iter().map(|expr| {
            let term = resolver.plan_term(None, query, expr, derived.is_some()).ok()?;
            Some(if matches!(expr, Expr::Call { sql: Some(_), .. }) { format!("({term})") } else { term })
        })
            .collect::<Option<_>>()?;
        let conditions = query.filter.iter().map(|predicate|
            super::super::filter(resolver, query, &range.alias, predicate).ok()
        ).collect::<Option<_>>()?;
        Some(Self { range, targets, derived, conditions })
    }

    pub(super) fn keys(targets: &[String], keys: &[SortKey]) -> Option<String> {
        keys.iter().map(|key| {
            let mut name = targets.get(key.slot.0)?.clone();
            if key.descending { name.push_str(" DESC"); }
            if key.nulls_first != key.descending {
                name.push_str(if key.nulls_first { " NULLS FIRST" } else { " NULLS LAST" });
            }
            Some(name)
        }).collect::<Option<Vec<_>>>().map(|keys| keys.join(", "))
    }

    pub(super) fn render(&self, access: &Access<'_>, mut node: &Node) -> Option<Vec<String>> {
        let mut lines = Vec::new();
        let mut indent = String::new();
        let mut targets = &self.targets;
        let mut derived = self.derived.as_ref();
        let mut after_unique = false;
        let mut parallel = false;
        loop {
            let prefix = if lines.is_empty() { String::new() } else { format!("{indent}->  ") };
            match node {
                Node::Projection { .. } if after_unique && derived.is_some() => {
                    let (alias, inner) = derived.take()?;
                    lines.push(format!("{prefix}Subquery Scan on {alias}"));
                    targets = inner;
                }
                Node::Projection { input, .. } | Node::Filter { input, .. } => {
                    node = input;
                    continue;
                }
                Node::Gather { splits, keys, .. } => {
                    parallel = true;
                    let kind = if keys.is_empty() { "Gather" } else { "Gather Merge" };
                    lines.push(format!("{prefix}{kind}"));
                    let pad = " ".repeat(prefix.len() + 2);
                    lines.push(format!("{pad}Workers Planned: {}", 1 + splits.len()));
                }
                Node::Aggregate { sets, input_layout, expressions, keys, .. }
                    if parallel && executor::plan::hash_group_keys(sets, input_layout, expressions) => {
                    lines.push(format!("{prefix}HashAggregate"));
                    let pad = " ".repeat(prefix.len() + 2);
                    lines.push(format!("{pad}Group Key: {}", Self::keys(targets, keys)?));
                }
                Node::Limit { .. } => lines.push(format!("{prefix}Limit")),
                Node::Distinct { .. } => {
                    lines.push(format!("{prefix}Unique"));
                    after_unique = true;
                }
                Node::Sort { keys, presorted, .. } => {
                    let method = if *presorted == 0 { "Sort" } else { "Incremental Sort" };
                    lines.push(format!("{prefix}{method}"));
                    let pad = " ".repeat(prefix.len() + 2);
                    lines.push(format!("{pad}Sort Key: {}", Self::keys(targets, keys)?));
                    if *presorted > 0 {
                        lines.push(format!("{pad}Presorted Key: {}", Self::keys(targets, keys.get(..*presorted)?)?));
                    }
                }
                Node::Scan { .. } => {
                    let name = self.range.path(access, node, false)?;
                    let mode = if parallel { "Parallel " } else { "" };
                    lines.push(format!("{prefix}{mode}{name}"));
                    if !self.conditions.is_empty() {
                        let mut condition = self.conditions.join(" AND ");
                        if self.conditions.len() > 1 { condition = format!("({condition})"); }
                        lines.push(format!("{}  Filter: {condition}", " ".repeat(prefix.len())));
                    }
                    return Some(lines);
                }
                _ => return None,
            }
            indent = " ".repeat(prefix.len() + 2);
            node = node.unary_input()?;
        }
    }
}

/// Follow actual projected key slots back to the input scan. Computed
/// expressions need their own deparser and cannot borrow a column label.
pub(super) fn projection_names(access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
    use executor::plan::Projection;
    let Node::Projection { expressions, .. } = node else { return None };
    let count = match expressions {
        Projection::Prefix(width) => *width,
        Projection::Expressions { items, .. } => items.len(),
    };
    let mut names = Vec::new();
    for i in 0..count {
        let name = input_name(access, node, i)?;
        if !names.contains(&name) { names.push(name); }
    }
    Some(names)
}

pub(super) fn input_names(access: &Access<'_>, node: &Node, keys: &[SortKey]) -> Option<Vec<String>> {
    let mut labels = vec![String::new(); keys.iter().map(|k| k.slot.0).max()? + 1];
    for key in keys {
        labels[key.slot.0] = input_name(access, node, key.slot.0)?;
    }
    Some(labels)
}

pub(super) fn input_name(access: &Access<'_>, node: &Node, mut index: usize) -> Option<String> {
    use executor::plan::{Projection, ProjectionItem};
    let mut child = node;
    while let Node::Projection { input, expressions } = child {
        match expressions {
            Projection::Prefix(width) if index < *width => {}
            Projection::Expressions { items, .. } => {
                index = match items.get(index)? {
                    ProjectionItem::Forward(slot) => slot.0,
                    ProjectionItem::Compute { expr, .. } => expr.input_slot()?.0,
                    ProjectionItem::Constant(_) => return None,
                };
            }
            _ => return None,
        }
        child = input;
    }
    while let Node::Filter { input, .. } = child { child = input; }
    let Node::Scan { table, .. } = child else { return None };
    let binding = access.binding(table).ok()?;
    let name = &binding.table.codec().columns().get(index)?.name;
    Some(quote(String::from_utf8(name.clone()).ok()?))
}
