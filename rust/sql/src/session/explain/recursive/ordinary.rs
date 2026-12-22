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

//! Trace ordinal projections through inline WITH scopes. A named CTE Scan
//! is only valid when the compiled input reads that materialization slot.
use super::super::relational::Range;
use super::{
    bare, columns, ident, select, source, system_view, walk_definitions, Access, Inner, JoinMethod,
    Node, Parameters, Path, Query, QueryRows, QuerySource, Source,
};
use executor::plan::{PrimaryKeySelection, PrimaryScan, ScanAccess};
use query::{CommonTableExpr, RangeTableEntry as Entry};

enum Leaf {
    Relation(Range, String),
    Shared(usize, String),
    Constant,
}

struct Scan {
    leaf: Leaf,
    output: Vec<String>,
    filter: Option<String>,
    lock: Option<(String, Vec<String>)>,
}

impl Scan {
    fn capture<'a>(
        access: &Access<'_>,
        q: &'a Query<'a>,
        scopes: &mut Vec<&'a [CommonTableExpr<'a>]>,
        verbose: bool,
    ) -> Option<Self> {
        if q.set.is_some()
            || q.limit.is_some()
            || q.grouping.is_some()
            || q.options.distinct
            || !q.order.is_empty()
            || !q.having.is_empty()
            || !q.subqueries.is_empty()
        {
            return None;
        }
        let resolver = access.resolver().ok()?;
        if !q.common_tables.is_empty() {
            scopes.push(&q.common_tables);
        }
        let entry = match &q.relations[..] {
            [] if !q.options.values_list && q.filter.is_empty() => {
                return Some(Self {
                    leaf: Leaf::Constant,
                    output: q
                        .projection
                        .iter()
                        .map(|p| resolver.plan_term(None, q, &p.expression, true).ok())
                        .collect::<Option<_>>()?,
                    filter: None,
                    lock: None,
                })
            }
            [entry] => entry,
            _ => return None,
        };
        let mut scan = match entry {
            Entry::CommonTable { reference, .. } => {
                let index = scopes.len().checked_sub(reference.levels + 1)?;
                let scope = scopes[index];
                let def = scope.get(reference.index)?;
                scopes.truncate(index);
                if reference.index > 0 {
                    scopes.push(&scope[..reference.index]);
                }
                Self::capture(access, &def.query, scopes, verbose)?
            }
            Entry::Derived {
                query,
                lateral: false,
                ..
            } => Self::capture(access, query, scopes, verbose)?,
            Entry::Table(table) => {
                let alias = ident(entry.visible_name())?;
                let common = table.id == catalog::Oid::INVALID;
                let (leaf, fields) = if common {
                    let slot = access.common.iter().position(|c| c.name == table.name)?;
                    let shared = source(access, slot, entry.visible_name(), None)?;
                    (Leaf::Shared(slot, shared.scan.name), shared.columns)
                } else {
                    (
                        Leaf::Relation(Range::new(entry)?, alias.clone()),
                        Vec::new(),
                    )
                };
                let mut filter = String::new();
                let mut output = Vec::new();
                for target in &q.projection {
                    let (value, conditions) = resolver
                        .scan_terms(
                            &[],
                            q,
                            &target.expression,
                            verbose.then_some(alias.as_str()),
                            &fields,
                        )
                        .ok()?;
                    output.push(value);
                    filter = conditions;
                }
                return Some(Self {
                    leaf,
                    output,
                    filter: (!filter.is_empty()).then_some(filter),
                    lock: None,
                });
            }
            _ => return None,
        };
        let (output, filter) = if matches!(entry, Entry::Derived { query, .. } if query.lock.is_some())
        {
            let alias = ident(entry.visible_name())?;
            let Entry::Derived { query, .. } = entry else {
                return None;
            };
            let names = query
                .projection
                .iter()
                .map(|p| Some(format!("{alias}.{}", ident(&p.display_name)?)))
                .collect::<Option<Vec<_>>>()?;
            scan.lock = Some((alias, scan.output.clone()));
            resolver.projected_terms(q, &names).ok()?
        } else {
            resolver.projected_terms(q, &scan.output).ok()?
        };
        scan.output = output;
        if !filter.is_empty() {
            if scan.filter.is_some() {
                return None;
            }
            scan.filter = Some(filter);
        }
        Some(scan)
    }

    fn render(self, access: &Access<'_>, node: &Node, verbose: bool) -> Option<Path> {
        let node = bare(node);
        let leaf = match node {
            Node::LockRows { input, .. } if self.lock.is_some() => bare(input),
            _ if self.lock.is_none() => node,
            _ => return None,
        };
        let mut path = match (self.leaf, leaf) {
            (
                Leaf::Relation(range, alias),
                Node::Scan {
                    table,
                    access: ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Full)),
                },
            ) => {
                let label = range.scan(access, table, verbose)?;
                if let Some((sub, mut targets)) = self.lock {
                    let table = access.binding(table).ok()?;
                    targets.extend(super::super::mutation::row_identity(&table.table, &alias).ok()?);
                    let mut lock = Path::new("LockRows".into(), targets.clone());
                    lock.inputs.push(Path::new(label, targets));
                    let mut parent = Path::new(format!("Subquery Scan on {sub}"), self.output);
                    parent.inputs.push(lock);
                    parent
                } else {
                    Path::new(label, self.output)
                }
            }
            (Leaf::Shared(slot, label), Node::Scan { table, .. })
                if table.common_slot() == Some(slot) =>
            {
                Path::new(label, self.output)
            }
            (Leaf::Constant, Node::OneRow) => Path::new("Result".into(), self.output),
            _ => return None,
        };
        path.filter = self.filter.map(|f| ("Filter", f));
        Some(path)
    }
}

struct Pair {
    inputs: [Source; 2],
    output: Vec<String>,
}
impl Pair {
    fn capture(access: &Access<'_>, q: &Query<'_>) -> Option<Self> {
        let [left, right] = &q.relations[..] else {
            return None;
        };
        let read = |entry: &Entry<'_>| {
            let table = entry.named_table()?;
            let slot = access.common.iter().position(|c| c.name == table.name)?;
            source(access, slot, entry.visible_name(), None)
        };
        let inputs = [read(left)?, read(right)?];
        let output = q
            .projection
            .iter()
            .map(|target| {
                let query::Expr::Column(query::ColumnRef::Column(var)) = &target.expression else {
                    return None;
                };
                inputs
                    .get(var.relation.0)?
                    .scan
                    .output
                    .get(var.catalog_id()?.0.checked_sub(1)? as usize)
                    .cloned()
            })
            .collect::<Option<_>>()?;
        if q.filter.len() != 1 || !matches!(q.filter[0], query::Predicate::Compare { .. }) {
            return None;
        }
        Some(Self { inputs, output })
    }
    fn render(self, node: &Node) -> Option<Path> {
        let Node::Join {
            outer,
            inner: Inner::Table(rhs),
            method: JoinMethod::Merge { keys },
            ..
        } = bare(node)
        else {
            return None;
        };
        let Node::Scan { table, .. } = bare(outer) else {
            return None;
        };
        let [(a, b)] = keys.as_slice() else {
            return None;
        };
        let [left, right] = self.inputs;
        if table.common_slot() != Some(left.slot) || rhs.common_slot() != Some(right.slot) {
            return None;
        }
        let l = left.scan.output.get(a.0)?.clone();
        let r = right.scan.output.get(b.0)?.clone();
        let mut join = Path::new("Merge Join".into(), self.output);
        join.filter = Some(("Merge Cond", format!("({l} = {r})")));
        // merge_join sorts each full input on its bound key before matching runs.
        for (source, key) in [(left, l), (right, r)] {
            let mut sort = Path::new("Sort".into(), source.scan.output.clone());
            sort.filter = Some(("Sort Key", key));
            sort.inputs.push(source.scan);
            join.inputs.push(sort);
        }
        Some(join)
    }
}

pub(super) fn plan(
    access: &Access<'_>,
    part: QuerySource<'_>,
    types: Parameters<'_>,
    verbose: bool,
) -> error::Result<(Vec<crate::SelectColumn>, Option<Path>)> {
    let resolver = access.resolver()?;
    let analyzed = select::analyze_select(
        resolver,
        b"",
        part,
        select::SelectPurpose::Execute(types),
        || Ok(access),
    )?;
    let single = Scan::capture(access, &analyzed.query, &mut Vec::new(), verbose);
    let pair = Pair::capture(access, &analyzed.query);
    let compiled = analyzed.plan(resolver)?;
    let path = single
        .and_then(|s| s.render(access, compiled.root(), verbose))
        .or_else(|| pair.and_then(|p| p.render(compiled.root())));
    Ok((compiled.columns().to_vec(), path))
}

pub(in crate::session::explain) fn describe(
    access: &Access<'_>,
    query: QuerySource<'_>,
    types: Parameters<'_>,
    verbose: bool,
) -> error::Result<Option<QueryRows>> {
    let mut defs = Vec::new();
    let mut complete = true;
    let root = if query.node.requires_cte_materialization() {
        if query
            .node
            .with_clause()
            .definitions()
            .any(|d| d.query.as_query().is_none())
        {
            return Ok(None);
        }
        let common = walk_definitions(
            access,
            query,
            types,
            executor::ExecContext::default(),
            &query.node.required_ctes(),
            |scope, part| {
                let (columns, path) = plan(scope, part, types, verbose)?;
                let name = query
                    .node
                    .with_clause()
                    .definitions()
                    .nth(scope.common.len())
                    .and_then(|d| ident(d.name.as_text()));
                if let Some(def) = name.zip(path) {
                    defs.push(def);
                } else {
                    complete = false;
                }
                Ok((columns, vec![]))
            },
        )?;
        if !complete {
            return Ok(None);
        }
        let body = query.node.without_with_clause();
        plan(
            &access.with_common(&common),
            QuerySource {
                node: &body,
                ..query
            },
            types,
            verbose,
        )?
        .1
    } else {
        plan(access, query, types, verbose)?.1
    };
    let Some(mut path) = root else {
        return Ok(None);
    };
    path.definitions = defs;
    let mut lines = Vec::new();
    path.render(&mut lines, "", verbose);
    Ok(Some((
        columns(),
        lines
            .into_iter()
            .map(|s| vec![system_view::text(s)])
            .collect(),
    )))
}

/// A startup condition can bypass the product entirely. The inner query
/// feeds a buffered row set, with only the values retained by its projection.
pub(in crate::session::explain) struct Product {
    left: Range,
    right: Range,
    left_output: Vec<String>,
    right_output: Vec<String>,
    joined: Vec<String>,
    filter: String,
    output: Vec<String>,
}

impl Product {
    pub(in crate::session::explain) fn capture(
        resolver: catalog::Resolver<'_, '_>,
        q: &Query<'_>,
    ) -> Option<Self> {
        let [outer @ Entry::Table(table), Entry::Derived {
            query: inner,
            lateral: false,
            ..
        }] = &q.relations[..]
        else {
            return None;
        };
        let [right @ Entry::Table(_)] = &inner.relations[..] else {
            return None;
        };
        let [test @ query::Predicate::Compare {
            left: a, right: b, ..
        }] = &q.filter[..]
        else {
            return None;
        };
        if a.depends_on_row() || b.depends_on_row() || !inner.filter.is_empty() {
            return None;
        }
        let outer_name = ident(outer.visible_name())?;
        let left_output = resolver
            .plan_attributes(table.id)
            .ok()?
            .into_iter()
            .map(|n| format!("{outer_name}.{n}"))
            .collect();
        let right_output = inner
            .projection
            .iter()
            .map(|t| {
                if !matches!(t.expression, query::Expr::Column(_)) {
                    return None;
                }
                resolver.plan_term(None, inner, &t.expression, true).ok()
            })
            .collect::<Option<Vec<_>>>()?;
        let mut joined = Vec::new();
        let mut output = Vec::new();
        for target in &q.projection {
            let e = &target.expression;
            let label = resolver.expanded_plan_term(q, e, true).ok()?;
            if e.depends_on_row() {
                if !matches!(e, query::Expr::Column(_)) {
                    return None;
                }
                if !joined.contains(&label) {
                    joined.push(label.clone());
                }
            }
            output.push(label);
        }
        let filter = resolver
            .plan_term(
                None,
                q,
                &query::Expr::Predicate(Box::new(test.clone())),
                true,
            )
            .ok()?;
        Some(Self {
            left: Range::new(outer)?,
            right: Range::new(right)?,
            left_output,
            right_output,
            joined,
            filter,
            output,
        })
    }

    pub(in crate::session::explain) fn render(
        self,
        access: &Access<'_>,
        node: &Node,
        verbose: bool,
    ) -> Option<Vec<String>> {
        let Node::Projection { input, .. } = node else {
            return None;
        };
        let Node::Filter { input, predicates } = input.as_ref() else {
            return None;
        };
        let [p] = predicates.as_slice() else {
            return None;
        };
        if !scalar::startup_test(p) {
            return None;
        }
        let Node::Join {
            outer,
            inner: Inner::Query(plan),
            method: JoinMethod::NestedLoop { probe: None },
            condition,
        } = input.as_ref()
        else {
            return None;
        };
        if condition.lateral
            || !condition.predicates.is_empty()
            || !condition.on_probes.is_empty()
            || condition.left_nulls.is_some()
            || condition.output != executor::plan::JoinOutput::Matches
            || !matches!(condition.reuse, executor::plan::InnerReuse::Scan)
        {
            return None;
        }
        let scan = |range: Range, node: &Node, output| {
            let Node::Scan {
                table,
                access: ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Full)),
            } = node
            else {
                return None;
            };
            Some(Path::new(range.scan(access, table, verbose)?, output))
        };
        let Node::Projection { input, .. } = &plan.root else {
            return None;
        };
        if plan.output.len() != self.right_output.len() {
            return None;
        }
        let mut buffer = Path::new("Materialize".into(), self.right_output.clone());
        buffer
            .inputs
            .push(scan(self.right, input, self.right_output)?);
        let mut join = Path::new("Nested Loop".into(), self.joined);
        join.inputs = vec![scan(self.left, outer, self.left_output)?, buffer];
        let mut root = Path::new("Result".into(), self.output);
        root.filter = Some(("One-Time Filter", self.filter));
        root.inputs.push(join);
        let mut lines = Vec::new();
        root.render(&mut lines, "", verbose);
        Some(lines)
    }
}
