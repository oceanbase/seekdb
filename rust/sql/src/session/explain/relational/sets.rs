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
    verbose: bool,
    targets: Vec<String>,
    filters: Vec<String>,
    source: Source,
}

enum Source {
    Table(Range, Vec<query::Expr>),
    Values(String),
    Function(String),
    Subquery { alias: String, child: Box<Labels> },
    Filtered { alias: String, child: Box<Labels> },
    Result,
    Convert(Box<Labels>),
    Lateral(Range, Box<Labels>),
    Probe(Range, Vec<Range>),
    Empty(String),
    Set(Vec<Labels>),
}

impl Labels {
    pub(super) fn capture(
        resolver: catalog::Resolver<'_, '_>,
        query: &Query<'_>,
        verbose: bool,
    ) -> Option<Self> {
        if let [RangeTableEntry::Derived { query: child, lateral: false, .. }, outer] = query.relations.as_slice() {
            let query::Source::Join { kind: query::JoinKind::Inner, .. } = query.sources.single_root()? else { return None };
            let query::SetInput::Compound(branches) = &child.set.as_ref()?.input else { return None };
            if verbose || !query.filter.is_empty() { return None; }
            let ranges = branches.iter().map(|branch| {
                let [entry] = branch.query.relations.as_slice() else { return None };
                Range::new(entry)
            }).collect::<Option<_>>()?;
            return Some(Self {
                verbose, targets: Vec::new(), filters: Vec::new(),
                source: Source::Probe(Range::new(outer)?, ranges),
            });
        }
        if let [outer, RangeTableEntry::Derived { query: child, lateral: true, .. }] = query.relations.as_slice() {
            let query::Source::Join { kind: query::JoinKind::Left | query::JoinKind::Inner, conditions, .. } = query.sources.single_root()? else {
                return None;
            };
            if verbose || !conditions.iter().all(|p|
                matches!(p, query::Predicate::Truth(query::Expr::Boolean(true))))
            {
                return None;
            }
            let set = child.set.as_ref()?;
            if !matches!(set.operator, sql_types::query::SetOperator::UnionAll
                | sql_types::query::SetOperator::Except | sql_types::query::SetOperator::ExceptAll
                | sql_types::query::SetOperator::Intersect | sql_types::query::SetOperator::IntersectAll)
            { return None; }
            let filters = query.filter.iter().map(|p| super::predicate_label(resolver, query, p, false))
                .collect::<Option<_>>()?;
            let query::SetInput::Compound(branches) = &set.input else { return None };
            let mut inputs = Vec::new();
            for branch in branches {
                let q = &branch.query;
                if branch.execution != query::SetBranchExecution::Read { return None; }
                let filters = q.filter.iter().map(|p| resolver.plan_term(Some(query), q,
                    &query::Expr::Predicate(Box::new(p.clone())), false).ok()).collect::<Option<_>>()?;
                let targets = q.projection.iter().map(|item|
                    resolver.plan_term(Some(query), q, &item.expression, true).ok()).collect::<Option<_>>()?;
                let source = match q.relations.as_slice() {
                    [entry] => Source::Table(Range::new(entry)?, Vec::new()),
                    [] if q.set.is_none() => Source::Result,
                    _ => return None,
                };
                inputs.push(Self { verbose, source, filters, targets });
            }
            let child = Self { verbose, source: Source::Set(inputs), targets: Vec::new(), filters: Vec::new() };
            return Some(Self {
                verbose, targets: Vec::new(), filters,
                source: Source::Lateral(Range::new(outer)?, Box::new(child)),
            });
        }
        // A simple SELECT * may keep a filter above a set operation when
        // one of its projections is volatile or returns a set of rows.
        if let [RangeTableEntry::Derived {
            query: child,
            alias,
            ..
        }] = query.relations.as_slice()
        {
            let prefix = query.projection.iter().enumerate().all(|(index, item)| {
                matches!(&item.expression, query::Expr::Column(query::ColumnRef::Column(var))
                    if var.relation.0 == 0 && var.identity == query::ColumnIdentity::Output(query::OutputOrdinal(index)))
            });
            if prefix
                && query.options.distinct
                && query.filter.is_empty()
                && query.projection.len() < child.projection.len()
                && child
                    .set
                    .as_ref()
                    .is_some_and(|s| s.operator == sql_types::query::SetOperator::UnionAll)
            {
                let labels = Self::branch(resolver, child, &mut BTreeSet::new(), verbose)?;
                let Source::Set(branches) = labels.source else {
                    return None;
                };
                let mut names = BTreeSet::new();
                let mut streams = Vec::new();
                for branch in branches {
                    let alias =
                        sql_types::postgres::identifier::unique("unnamed_subquery", &mut names);
                    let targets = child
                        .projection
                        .iter()
                        .take(query.projection.len())
                        .map(|target| {
                            let column =
                                quote(String::from_utf8(target.display_name.to_vec()).ok()?);
                            Some(format!("{alias}.{column}"))
                        })
                        .collect::<Option<_>>()?;
                    streams.push(Self {
                        verbose,
                        targets,
                        filters: Vec::new(),
                        source: Source::Subquery {
                            alias,
                            child: Box::new(branch),
                        },
                    });
                }
                return Some(Self {
                    verbose,
                    targets: streams.first()?.targets.clone(),
                    filters: Vec::new(),
                    source: Source::Set(streams),
                });
            }
            if prefix
                && query.projection.len() == child.projection.len()
                && (matches!(
                    child.set.as_deref().map(|s| &s.input),
                    Some(query::SetInput::Compound(_))
                ) || (child.options.distinct && !verbose && !query.options.distinct
                    && query.order.is_empty() && query.grouping.is_none()
                    && (!query.filter.is_empty() || !child.filter.is_empty())
                    && matches!(child.relations.as_slice(), [RangeTableEntry::Table(_)])))
            {
                let inner = Self::branch(resolver, child, &mut BTreeSet::new(), verbose)?;
                if query.filter.is_empty() {
                    return Some(inner);
                }
                let alias = quote(String::from_utf8(alias.to_vec()).ok()?);
                let targets = query
                    .projection
                    .iter()
                    .map(|item| resolver.plan_term(None, query, &item.expression, true).ok())
                    .collect::<Option<_>>()?;
                let filters = query
                    .filter
                    .iter()
                    .map(|p| super::predicate_label(resolver, query, p, true))
                    .collect::<Option<_>>()?;
                return Some(Self {
                    verbose,
                    targets,
                    filters,
                    source: Source::Filtered {
                        alias,
                        child: Box::new(inner),
                    },
                });
            }
        }
        let (query, outer) = match query.relations.as_slice() {
            [RangeTableEntry::Derived { query: inner, .. }]
                if query.filter.is_empty()
                    && query
                        .projection
                        .iter()
                        .all(|item| item.expression.contains_aggregate()) =>
            {
                (inner.as_ref(), Some(query))
            }
            _ => (query, None),
        };
        let query::SetInput::Compound(_) = &query.set.as_ref()?.input else {
            return None;
        };
        let mut labels = Self::branch(resolver, query, &mut BTreeSet::new(), verbose)?;
        if let Some(outer) = outer.filter(|_| verbose) {
            let mut term = resolver.plan_renderer(outer, catalog::Oid::INVALID, "", Some(labels.targets.clone())).ok()?;
            labels.targets = outer.projection.iter().map(|item| term(&item.expression).ok()).collect::<Option<_>>()?;
        }
        Some(labels)
    }

    fn empty(q: &Query<'_>, verbose: bool) -> Option<Self> {
        let mut names = BTreeSet::new();
        let source = match q.set.as_deref().map(|s| &s.input) {
            Some(query::SetInput::Compound(branches)) => {
                let inputs = branches
                    .iter()
                    .map(|_| {
                        sql_types::postgres::identifier::unique("unnamed_subquery", &mut names)
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("Aggregate on {inputs}")
            }
            _ => "Scan on unnamed_subquery".to_owned(),
        };
        let targets = q
            .projection
            .iter()
            .map(|item| {
                let name = quote(String::from_utf8(item.display_name.to_vec()).ok()?);
                Some(format!("unnamed_subquery.{name}"))
            })
            .collect::<Option<_>>()?;
        Some(Self {
            verbose,
            targets,
            filters: Vec::new(),
            source: Source::Empty(source),
        })
    }

    fn branch(
        resolver: catalog::Resolver<'_, '_>,
        q: &Query<'_>,
        used: &mut BTreeSet<String>,
        verbose: bool,
    ) -> Option<Self> {
        if let Some(set) = &q.set {
            if let query::SetInput::Compound(branches) = &set.input {
                use query::SetBranchExecution::{Empty, Pruned, Read};
                let mut children = Vec::new();
                for branch in branches {
                    match branch.execution {
                        Pruned => continue,
                        Empty => children.push(Self::empty(&branch.query, verbose)?),
                        Read => {
                            children.push(Self::branch(resolver, &branch.query, used, verbose)?)
                        }
                    }
                }
                match children.len() {
                    0 => return Self::empty(q, verbose),
                    1 => return children.pop(),
                    _ => {}
                }
                let mut targets = children.first()?.targets.clone();
                if let Some(first) = branches.iter().find(|b| b.execution != Pruned) {
                    if matches!(children[0].source, Source::Table(..) | Source::Result) {
                        for (target, item) in targets.iter_mut().zip(&first.query.projection) {
                            if !matches!(item.expression, query::Expr::Column(_)) {
                                *target = format!("({target})");
                            }
                        }
                    }
                }
                let set_labels = Self {
                    verbose, targets, filters: Vec::new(), source: Source::Set(children),
                };
                if set.operator == sql_types::query::SetOperator::UnionAll
                    && q.projection.iter().any(|t| !matches!(t.expression, query::Expr::OutputRef { .. }))
                {
                    return Some(Self {
                        verbose, targets: set_labels.targets.clone(), filters: Vec::new(),
                        source: Source::Convert(Box::new(set_labels)),
                    });
                }
                return Some(set_labels);
            }
        }
        let (source, targets, filters) = match q.relations.as_slice() {
            [left @ RangeTableEntry::Table(_), right @ RangeTableEntry::Table(_)]
                if !verbose && q.filter.is_empty() =>
            {
                let query::Source::Join { kind: query::JoinKind::Inner, conditions, .. } = q.sources.single_root()? else {
                    return None;
                };
                let filters = conditions.iter().filter(|p| matches!(p,
                    query::Predicate::Compare {
                        left: query::Expr::Column(query::ColumnRef::Column(v)), right, ..
                    } if v.relation.0 == 1 && !right.depends_on_row()
                )).map(|p| resolver.plan_term(None, q, &query::Expr::Predicate(Box::new(p.clone())), false).ok())
                    .collect::<Option<_>>()?;
                let targets = q.projection.iter().map(|item| resolver.plan_term(None, q, &item.expression, true).ok())
                    .collect::<Option<_>>()?;
                (Source::Probe(Range::new(right)?, vec![Range::new(left)?]), targets, filters)
            }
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
                    .map(|p| {
                        if let Some((expr, bound)) = crate::rows::text_equality(p) {
                            let value = std::str::from_utf8(bound.as_bytes().ok()??).ok()?.replace('\'', "''");
                            let key = if verbose {
                                term(expr).ok()?
                            } else {
                                resolver.plan_term(None, q, expr, false).ok()?
                            };
                            return Some(format!("({key} = '{value}'::text)"));
                        }
                        if verbose {
                            term(&query::Expr::Predicate(Box::new(p.clone()))).ok()
                        } else {
                            super::predicate_label(resolver, q, p, false)
                        }
                    })
                    .collect::<Option<_>>()?;
                (Source::Table(range, q.projection.iter().map(|t| t.expression.clone()).collect()), targets, filters)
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
            [RangeTableEntry::Generator {
                argument,
                alias,
                name,
                ..
            }] if q.filter.is_empty() => {
                let function = match argument {
                    query::Expr::Call {
                        function: super::Function::Sql { oid, .. },
                        ..
                    } => resolver.qualified_function_label(*oid).ok()?,
                    _ => quote(String::from_utf8(name.to_vec()).ok()?),
                };
                let base = std::str::from_utf8(alias).ok()?;
                let alias = quote(sql_types::postgres::identifier::unique(base, used));
                let label = if alias == function {
                    function
                } else {
                    format!("{function} {alias}")
                };
                let targets = q
                    .projection
                    .iter()
                    .map(|item| resolver.plan_term(None, q, &item.expression, true).ok())
                    .collect::<Option<Vec<_>>>()?;
                (Source::Function(label), targets, Vec::new())
            }
            [] if q.filter.is_empty() => {
                let targets = q
                    .projection
                    .iter()
                    .map(|item| {
                        let expr = &item.expression;
                        // A set branch resolves unknown strings against its peers.
                        // Display the converted constant, including normalized digits.
                        if matches!(expr, query::Expr::Literal(l) if l.form == query::LiteralForm::Text) {
                            return resolver.plan_term(None,q,expr,false).ok().map(|s| format!("{s}::text"));
                        }
                        if let query::Expr::Call { function: query::Function::Cast | query::Function::CatalogCast { .. },
                            operands, return_type, .. } = expr {
                            if return_type.is_signed_integer() && matches!(operands.as_ref(),
                                [query::Expr::Literal(l)] if l.form == query::LiteralForm::Text) {
                                if let Some(value) = super::quantified::literal(expr) { return Some(value); }
                            }
                        }
                        resolver.plan_term(None, q, expr, false).ok()
                    })
                    .collect::<Option<_>>()?;
                (Source::Result, targets, Vec::new())
            }
            _ => return None,
        };
        Some(Self {
            verbose,
            source,
            targets,
            filters,
        })
    }

    fn parallel_aggregate(
        &self, access: &Access<'_>, local: &Node, workers: usize, depth: usize, lines: &mut Vec<String>,
    ) -> Option<()> {
        let Source::Set(branches) = &self.source else { return None };
        let Node::Aggregate { input, expressions, .. } = local else { return None };
        if !expressions.iter().all(|e| matches!(e, plan::AggregateExpr::Call(call) if call.is_partial())) {
            return None;
        }
        let Node::Projection { input, expressions: plan::Projection::Expressions { items, .. } } = &**input
            else { return None };
        let Node::Append { children } = &**input else { return None };
        if branches.len() != children.len() { return None; }
        let mut slots = Vec::new();
        let mut visit = |slot: scalar::InputSlot| {
            if !slots.contains(&slot.0) { slots.push(slot.0); }
        };
        for item in items {
            match item {
                plan::ProjectionItem::Forward(slot) => visit(*slot),
                plan::ProjectionItem::Compute { expr, .. } => expr.visit_inputs(&mut visit),
                plan::ProjectionItem::Constant(_) => (),
            }
        }
        let prefix = |offset| {
            let level = depth + offset;
            if level == 0 { String::new() } else { format!("{}->  ", " ".repeat(level * 6 - 4)) }
        };
        let pad = |offset| " ".repeat((depth + offset) * 6 + 2);
        let partial = self.targets.iter().map(|s| format!("PARTIAL {s}")).collect::<Vec<_>>();
        lines.push(format!("{}Finalize Aggregate", prefix(0)));
        if self.verbose {
            lines.push(format!("{}Output: {}", pad(0), self.targets.join(", ")));
        }
        lines.push(format!("{}Gather", prefix(1)));
        if self.verbose {
            let states = partial.iter().map(|s| format!("({s})")).collect::<Vec<_>>();
            lines.push(format!("{}Output: {}", pad(1), states.join(", ")));
        }
        lines.push(format!("{}Workers Planned: {workers}", pad(1)));
        lines.push(format!("{}Partial Aggregate", prefix(2)));
        if self.verbose {
            lines.push(format!("{}Output: {}", pad(2), partial.join(", ")));
        }
        lines.push(format!("{}Parallel Append", prefix(3)));
        for (branch, child) in branches.iter().zip(children) {
            let Source::Table(range, _) = &branch.source else { return None };
            let (table, _) = child.forwarded_scan()?;
            lines.push(format!("{}Parallel {}", prefix(4), range.scan(access, table, self.verbose)?));
            if self.verbose {
                let output = slots.iter().map(|&i| branch.targets.get(i).map(String::as_str)).collect::<Option<Vec<_>>>()?;
                lines.push(format!("{}Output: {}", pad(4), output.join(", ")));
            }
        }
        Some(())
    }

    pub(in super::super) fn render(&self, access: &Access<'_>, root: &Node) -> Option<Vec<String>> {
        let mut lines = Vec::new();
        self.node(access, root, 0, &mut lines)?;
        Some(lines)
    }

    // The executor balances binary merges. Display their actual input scans
    // together, retaining the namespace of each inheritance arm.
    fn merge_inputs(
        access: &Access<'_>, branches: &[Labels], node: &Node, depth: usize,
        lines: &mut Vec<String>, names: &mut BTreeSet<String>,
    ) -> Option<()> {
        let [branch] = branches else {
            let Node::MergeAppend { children, .. } = node else { return None };
            let mid = branches.len() / 2;
            Self::merge_inputs(access, &branches[..mid], &children[0], depth, lines, names)?;
            return Self::merge_inputs(access, &branches[mid..], &children[1], depth, lines, names);
        };
        if let Source::Table(range, expressions) = &branch.source {
            if let Node::MergeAppend { children, .. } = node {
                for child in children.iter() {
                    Self::merge_inputs(access, branches, child, depth, lines, names)?;
                }
                return Some(());
            }
            let mut scan = node;
            while let Node::Projection { input, .. } | Node::Sort { input, .. } = scan {
                scan = input;
            }
            if let Node::Scan { table, .. } = scan {
                let binding = access.binding(table).ok()?;
                let (slot, _) = binding.leaves().next()?;
                if slot > 0 && binding.table.has_descendants() {
                    let alias = sql_types::postgres::identifier::unique(&range.alias, names);
                    let quoted = quote(alias.clone());
                    let fields = binding.table.codec().columns().iter().map(|column| {
                        let name = quote(String::from_utf8(column.name.clone()).ok()?);
                        Some((column.id, format!("{quoted}.{name}")))
                    }).collect::<Option<_>>()?;
                    let resolver = access.resolver().ok()?;
                    let targets = expressions.iter().map(|expr|
                        resolver.write_term(&quoted, &fields, &[], expr).ok()
                    ).collect::<Option<_>>()?;
                    let leaf = Self {
                        source: Source::Table(Range { alias, schema: range.schema.clone() }, Vec::new()),
                        targets, verbose: branch.verbose, filters: branch.filters.clone(),
                    };
                    return leaf.node(access, node, depth, lines);
                }
            }
        }
        branch.node(access, node, depth, lines)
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
        if let Source::Convert(child) = &self.source {
            let Node::Projection { input, expressions: plan::Projection::Expressions { .. } } = node else {
                return None;
            };
            lines.push(format!("{prefix}Result"));
            if self.verbose {
                lines.push(format!("{pad}  Output: {}", self.targets.join(", ")));
            }
            return child.node(access, input, depth + 1, lines);
        }
        if let Source::Subquery { alias, child } = &self.source {
            let Node::Projection {
                input,
                expressions: plan::Projection::Prefix(width),
            } = node
            else {
                return None;
            };
            if *width != self.targets.len() {
                return None;
            }
            lines.push(format!("{prefix}Subquery Scan on {alias}"));
            if self.verbose {
                lines.push(format!("{pad}  Output: {}", self.targets.join(", ")));
            }
            return child.node(access, input, depth + 1, lines);
        }
        while let Node::Projection { input, .. } = node {
            node = input;
        }
        let output = |lines: &mut Vec<String>| {
            if self.verbose && !self.targets.is_empty() {
                lines.push(format!("{pad}  Output: {}", self.targets.join(", ")));
            }
        };
        match node {
            Node::Join { outer, inner: plan::Inner::Query(inner), condition, method: plan::JoinMethod::NestedLoop { .. } }
                if condition.lateral && condition.output == plan::JoinOutput::Matches && matches!(self.source, Source::Probe(..)) =>
            {
                let Source::Probe(range, probes) = &self.source else { return None };
                let scan = match &**outer {
                    Node::Filter { input, predicates } if predicates.len() == self.filters.len() => &**input,
                    scan if self.filters.is_empty() => scan,
                    _ => return None,
                };
                let Node::Scan { table, .. } = scan else { return None };
                let binding = access.binding(table).ok()?;
                lines.push(format!("{prefix}Nested Loop"));
                lines.push(format!("{pad}  ->  {}", range.path(access, scan, false)?));
                if !self.filters.is_empty() {
                    let mut filter = self.filters.join(" AND ");
                    if self.filters.len() > 1 { filter = format!("({filter})"); }
                    lines.push(format!("{pad}        Filter: {filter}"));
                }
                let (children, indent) = match &inner.root {
                    Node::Append { children } => {
                        lines.push(format!("{pad}  ->  Append"));
                        (children.as_slice(), "      ")
                    }
                    child => (std::slice::from_ref(child), ""),
                };
                if children.len() != probes.len() { return None; }
                for (probe, mut child) in probes.iter().zip(children) {
                    while let Node::Projection { input, .. } = child { child = input; }
                    let (path, cond) = probe.parameter_path(access, child, range, &binding.table)?;
                    lines.push(format!("{pad}{indent}  ->  {path}"));
                    lines.push(format!("{pad}{indent}        Index Cond: {cond}"));
                }
                Some(())
            }
            Node::BindOuter { input } => self.node(access, input, depth, lines),
            Node::Join { outer, inner: plan::Inner::Query(inner), condition, method: plan::JoinMethod::NestedLoop { .. } }
                if condition.lateral =>
            {
                let Source::Lateral(range, child) = &self.source else { return None };
                let join = match condition.output {
                    plan::JoinOutput::PreserveLeft { .. } => "Nested Loop Left Join",
                    plan::JoinOutput::Matches => "Nested Loop",
                    _ => return None,
                };
                let scan = match &**outer {
                    Node::Filter { input, predicates } if predicates.len() == self.filters.len() => &**input,
                    scan if self.filters.is_empty() => scan,
                    _ => return None,
                };
                lines.push(format!("{prefix}{join}"));
                lines.push(format!("{pad}  ->  {}", range.path(access, scan, self.verbose)?));
                if !self.filters.is_empty() {
                    let label = self.filters.join(" AND ");
                    let label = if self.filters.len() > 1 { format!("({label})") } else { label };
                    lines.push(format!("{pad}        Filter: {label}"));
                }
                child.node(access, &inner.root, depth + 1, lines)
            }
            Node::Values { rows } if rows.is_empty() => {
                let Source::Empty(replaces) = &self.source else {
                    return None;
                };
                lines.push(format!("{prefix}Result"));
                output(lines);
                if self.verbose {
                    lines.push(format!("{pad}  Replaces: {replaces}"));
                }
                lines.push(format!("{pad}  One-Time Filter: false"));
                Some(())
            }
            Node::Limit { input, .. } | Node::Page { input, .. } => {
                lines.push(format!("{prefix}Limit"));
                output(lines);
                self.node(access, input, depth + 1, lines)
            }
            Node::Sort {
                input,
                keys,
                presorted: 0,
                ..
            } => {
                lines.push(format!("{prefix}Sort"));
                output(lines);
                lines.push(format!(
                    "{pad}  Sort Key: {}",
                    ordered::Labels::keys(&self.targets, keys)?
                ));
                self.node(access, input, depth + 1, lines)
            }
            Node::Distinct { input, .. } => {
                lines.push(format!("{prefix}Unique"));
                output(lines);
                self.node(access, input, depth + 1, lines)
            }
            Node::Aggregate {
                hashed,
                input,
                input_layout,
                keys,
                sets,
                expressions,
            } => {
                if let Node::Gather { input: local, splits, keys: order, .. } = &**input {
                    if order.is_empty() && expressions.iter().all(|e|
                        matches!(e, plan::AggregateExpr::Call(call) if call.is_combine())) {
                        return self.parallel_aggregate(access, local, splits.len() + 1, depth, lines);
                    }
                }
                if *hashed || plan::hash_group_keys(sets, input_layout, expressions) && sets.len() == 1 {
                    lines.push(format!("{prefix}HashAggregate"));
                    output(lines);
                    if access
                        .settings
                        .is_some_and(|(_, s)| !s.boolean(variables::Key::EnableHashagg))
                    {
                        lines.push(format!("{pad}  Disabled: true"));
                    }
                    let group = keys
                        .iter()
                        .map(|key| self.targets.get(key.slot.0).map(String::as_str))
                        .collect::<Option<Vec<_>>>()?;
                    lines.push(format!("{pad}  Group Key: {}", group.join(", ")));
                } else if keys.is_empty() && sets.is_empty() {
                    lines.push(format!("{prefix}Aggregate"));
                    output(lines);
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
                output(lines);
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
                        let mut names = branches.iter().filter_map(|branch| match &branch.source {
                            Source::Table(range, _) => Some(range.alias.clone()),
                            _ => None,
                        }).collect();
                        let mid = branches.len() / 2;
                        Self::merge_inputs(access, &branches[..mid], &children[0], depth + 1, lines, &mut names)?;
                        return Self::merge_inputs(access, &branches[mid..], &children[1], depth + 1, lines, &mut names);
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
                let Source::Function(label) = &self.source else {
                    return None;
                };
                lines.push(format!("{prefix}Function Scan on {label}"));
                output(lines);
                Some(())
            }
            Node::Values { .. } => {
                let Source::Values(name) = &self.source else {
                    return None;
                };
                lines.push(format!("{prefix}Values Scan on {name}"));
                output(lines);
                Some(())
            }
            Node::Filter { input, predicates }
                if matches!(self.source, Source::Filtered { .. }) =>
            {
                let Source::Filtered { alias, child } = &self.source else {
                    return None;
                };
                if predicates.len() != self.filters.len() {
                    return None;
                }
                lines.push(format!("{prefix}Subquery Scan on {alias}"));
                output(lines);
                lines.push(format!("{pad}  Filter: {}", self.filters.join(" AND ")));
                child.node(access, input, depth + 1, lines)
            }
            Node::ProjectSet { input, .. } if matches!(self.source, Source::Result) => {
                lines.push(format!("{prefix}ProjectSet"));
                output(lines);
                self.node(access, input, depth + 1, lines)
            }
            Node::OneRow if matches!(self.source, Source::Result) => {
                lines.push(format!("{prefix}Result"));
                output(lines);
                Some(())
            }
            Node::Filter { .. } | Node::Scan { .. } => {
                let Source::Table(range, _) = &self.source else {
                    return None;
                };
                let (scan, count) = match node {
                    Node::Filter { input, predicates } => (&**input, predicates.len()),
                    _ => (node, 0),
                };
                if count != self.filters.len() {
                    return None;
                }
                let scan = if let Node::BindOuter { input } = scan { &**input } else { scan };
                let correlated = matches!(scan, Node::Scan {
                    access: plan::ScanAccess::Secondary { key: plan::IndexSearch::Outer { .. }, .. }, ..
                });
                let indexed = count == 1 && (correlated || matches!(scan,
                    Node::Scan {
                        access: plan::ScanAccess::Secondary {
                            key: plan::IndexSearch::Tuple(key), ..
                        }, ..
                    } if key.bound.len() == 1 && key.comparison == query::Comparison::Eq
                        && matches!(key.heap, None | Some(plan::HeapFetch::Condition(0)))
                ));
                lines.push(format!(
                    "{prefix}{}",
                    range.scan_path(access, scan, self.verbose, indexed)?
                ));
                output(lines);
                if count > 0 {
                    let filter = self.filters.join(" AND ");
                    let filter = if count == 1 {
                        filter
                    } else {
                        format!("({filter})")
                    };
                    let label = if indexed { "Index Cond" } else { "Filter" };
                    lines.push(format!("{pad}  {label}: {filter}"));
                }
                Some(())
            }
            _ => None,
        }
    }
}
