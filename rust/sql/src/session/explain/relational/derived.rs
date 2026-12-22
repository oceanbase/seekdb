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

//! Retain the output names and qualifiers of a derived relation while
//! following the physical order of filters, set expansion and grouping.
use super::*;

pub(in crate::session::explain) struct Labels {
    alias: String,
    output: Vec<String>,
    filters: Vec<String>,
    child_output: Vec<String>,
    child_filters: Vec<(String, Option<(u64, query::Comparison, i64)>)>,
    keys: Vec<String>,
    table: Option<(Range, Vec<String>)>,
    verbose: bool,
}

fn term(resolver: catalog::Resolver<'_, '_>, q: &Query<'_>, e: &Expr) -> Option<String> {
    if let Expr::Call {
        function: Function::Procedure(proc),
        operands,
        ..
    } = e
    {
        if let [arg] = operands.as_ref() {
            if e.returns_set() && arg.sql_type()?.oid().is_true_array() {
                let oid = arg.sql_type()?.oid();
                if let Some(value) = select::constant_value(arg).filter(|v| !v.is_null()) {
                    let raw = scalar::type_output(&value, oid).ok()?.replace('\'', "''");
                    let name = resolver.function_label(proc.oid).ok()?;
                    return Some(format!("{name}('{raw}'::{})", oid.display_name()));
                }
            }
        }
    }
    resolver.plan_term(None, q, e, true).ok()
}

fn condition(resolver: catalog::Resolver<'_, '_>, q: &Query<'_>, p: &Predicate) -> Option<String> {
    match p {
        Predicate::Truth(e) => term(resolver, q, e),
        _ => term(resolver, q, &Expr::Predicate(Box::new(p.clone()))),
    }
}

use super::Tree;

impl Labels {
    pub(super) fn capture(
        resolver: catalog::Resolver<'_, '_>,
        q: &Query<'_>,
        verbose: bool,
    ) -> Option<Self> {
        let [entry @ RangeTableEntry::Derived { query: child, .. }] = q.relations.as_slice() else {
            return None;
        };
        if !q.order.is_empty()
            || q.grouping.is_some()
            || !q.subqueries.is_empty()
            || q.options.distinct
            || q.projection.len() != child.projection.len()
            || child.options.distinct
            || !child.having.is_empty()
            || child.limit.is_some()
            || !child.order.is_empty()
            || !child.subqueries.is_empty()
            || (child.grouping.is_none()
                && !child
                    .projection
                    .iter()
                    .any(|i| i.expression.contains_set_returning_call()))
        {
            return None;
        }
        let alias = quote(String::from_utf8(entry.visible_name().to_vec()).ok()?);
        let output = q
            .projection
            .iter()
            .enumerate()
            .map(|(i, t)| {
                let Expr::Column(query::ColumnRef::Column(v)) = &t.expression else {
                    return None;
                };
                if v.identity != query::ColumnIdentity::Output(query::OutputOrdinal(i)) {
                    return None;
                }
                term(resolver, q, &t.expression)
            })
            .collect::<Option<Vec<_>>>()?;
        let filters = q
            .filter
            .iter()
            .map(|p| condition(resolver, q, p))
            .collect::<Option<Vec<_>>>()?;
        let child_filters = child
            .filter
            .iter()
            .map(|p| Some((condition(resolver, child, p)?, crate::rows::signed_bound(p))))
            .collect::<Option<Vec<_>>>()?;
        let mut keys = vec![];
        if let Some(group) = &child.grouping {
            if !group.sets.is_empty() || group.keys.is_empty() {
                return None;
            }
            for k in &group.keys {
                let e = match &k.expression {
                    Expr::OutputRef { index, .. } => &child.projection.get(index.0)?.expression,
                    e => e,
                };
                keys.push(term(resolver, child, e)?);
            }
        }
        let child_output = child
            .projection
            .iter()
            .map(|t| {
                let s = term(resolver, child, &t.expression)?;
                Some(
                    if keys.contains(&s) && !matches!(t.expression, Expr::Column(_)) {
                        format!("({s})")
                    } else {
                        s
                    },
                )
            })
            .collect::<Option<Vec<_>>>()?;
        let table = match child.relations.as_slice() {
            [] => None,
            [entry] => {
                let range = Range::new(entry)?;
                let alias = quote(range.alias.clone());
                let columns = resolver
                    .plan_attributes(entry.named_table()?.id)
                    .ok()?
                    .into_iter()
                    .map(|s| format!("{alias}.{s}"))
                    .collect();
                Some((range, columns))
            }
            _ => return None,
        };
        Some(Self {
            alias,
            output,
            filters,
            child_output,
            child_filters,
            keys,
            table,
            verbose,
        })
    }

    pub(super) fn render(self, access: &Access<'_>, root: &Node) -> Option<Vec<String>> {
        let mut tree = Tree {
            lines: vec![],
            pad: String::new(),
            verbose: self.verbose,
        };
        let Node::Projection {
            input,
            expressions: plan::Projection::Prefix(n),
        } = root
        else {
            return None;
        };
        if *n != self.output.len() {
            return None;
        }
        let mut node = input.as_ref();
        if !self.filters.is_empty() {
            let Node::Filter { input, predicates } = node else {
                return None;
            };
            if predicates.len() != self.filters.len() {
                return None;
            }
            tree.node(&format!("Subquery Scan on {}", self.alias), &self.output);
            tree.filter("Filter", &self.filters);
            node = input;
        }
        if !self.keys.is_empty() {
            let Node::Aggregate {
                input,
                hashed,
                keys,
                ..
            } = node
            else {
                return None;
            };
            if keys.len() != self.keys.len() {
                return None;
            }
            node = input;
            let sorted: Vec<_> = self
                .keys
                .iter()
                .map(|s| {
                    if self.child_output.contains(s) {
                        s.clone()
                    } else {
                        format!("({s})")
                    }
                })
                .collect();
            if *hashed {
                tree.node("HashAggregate", &self.child_output);
                tree.attr("Group Key", &self.keys.join(", "));
            } else {
                tree.node("GroupAggregate", &self.child_output);
                tree.attr("Group Key", &sorted.join(", "));
                let Node::Sort { input, keys, .. } = node else {
                    return None;
                };
                if keys.len() != sorted.len() {
                    return None;
                }
                tree.node("Sort", &sorted);
                tree.attr("Sort Key", &sorted.join(", "));
                node = input;
            }
        }
        let expanded = matches!(node, Node::ProjectSet { .. });
        match node {
            Node::ProjectSet { input, targets } => {
                let output = if self.keys.is_empty() {
                    &self.child_output
                } else {
                    &self.keys
                };
                if targets.len() != output.len() {
                    return None;
                }
                tree.node("ProjectSet", output);
                node = input;
            }
            Node::Projection { input, .. } if !self.keys.is_empty() => node = input,
            _ => return None,
        }
        if !self.child_filters.is_empty() {
            let Node::Filter { input, predicates } = node else {
                return None;
            };
            if predicates.len() != self.child_filters.len() {
                return None;
            }
            node = input;
        }
        let mut filters: Vec<_> = self
            .child_filters
            .iter()
            .map(|(text, _)| text.clone())
            .collect();
        match (&self.table, node) {
            (None, Node::OneRow) => {
                tree.node("Result", &[]);
                tree.filter("One-Time Filter", &filters);
            }
            (
                Some((range, columns)),
                Node::Scan {
                    table,
                    access: method,
                },
            ) => {
                let output = if expanded { columns } else { &self.keys };
                match method {
                    ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Full)) => {
                        tree.node(&range.scan(access, table, self.verbose)?, output);
                        tree.filter("Filter", &filters);
                    }
                    ScanAccess::Secondary {
                        index,
                        key: plan::IndexSearch::Tuple(search),
                    } if search.bitmap => {
                        let binding = access.binding(table).ok()?;
                        let (_, leaf) = binding.leaves().next()?;
                        let index = leaf.logical_indexes().find(|i| i.oid == *index)?;
                        let name = quote(String::from_utf8(index.name.to_vec()).ok()?);
                        let [bound] = search.bound.as_slice() else {
                            return None;
                        };
                        let probe = (index.column, search.comparison, bound.as_i64().ok()??);
                        let i = self
                            .child_filters
                            .iter()
                            .position(|(_, key)| *key == Some(probe))?;
                        let check = filters.remove(i);
                        tree.node(
                            &format!(
                                "Bitmap Heap Scan on {}",
                                range.relation(access, table, self.verbose)?
                            ),
                            output,
                        );
                        tree.attr("Recheck Cond", &check);
                        tree.filter("Filter", &filters);
                        tree.node(&format!("Bitmap Index Scan on {name}"), &[]);
                        tree.attr("Index Cond", &check);
                    }
                    _ => return None,
                }
            }
            _ => return None,
        }
        Some(tree.lines)
    }
}

/// A repeated subject in a row IN test lets a materialized subquery
/// compare its own output columns after expanding its set expressions.
pub(in crate::session::explain) struct Expanded {
    outer: Range,
    inner: Range,
    output: Vec<String>,
    key: String,
    columns: Vec<String>,
    result: Vec<String>,
    calls: Vec<String>,
    alias: String,
    verbose: bool,
}

impl Expanded {
    pub(super) fn capture(
        resolver: catalog::Resolver<'_, '_>,
        q: &Query<'_>,
        verbose: bool,
    ) -> Option<Self> {
        let [outer] = q.relations.as_slice() else {
            return None;
        };
        let [sub] = q.subqueries.as_slice() else {
            return None;
        };
        let [inner] = sub.relations.as_slice() else {
            return None;
        };
        let [Predicate::Compare {
            left: Expr::Row(subjects),
            operator,
            right: Expr::Quantified { any: true, .. },
            ..
        }] = q.filter.as_slice()
        else {
            return None;
        };
        let [first, last] = subjects.as_slice() else {
            return None;
        };
        if operator.operation() != Some(query::Comparison::Eq)
            || first != last
            || sub.projection.len() != 2
            || sub.grouping.as_ref()?.keys.len() != 1
            || !sub.filter.is_empty()
            || !sub.having.is_empty()
            || !q.order.is_empty()
            || !q
                .projection
                .iter()
                .all(|item| matches!(&item.expression, Expr::Column(_)))
        {
            return None;
        }
        let range = Range::new(outer)?;
        let alias = sql_types::postgres::identifier::unique(
            "unnamed_subquery",
            &mut [range.alias.clone()].into(),
        );
        let name = |e| resolver.plan_term(None, q, e, true).ok();
        let mut calls = Vec::new();
        let mut columns = Vec::new();
        let mut result = Vec::new();
        for target in &sub.projection {
            let expr = &target.expression;
            result.push(resolver.expanded_plan_term(sub, expr, true).ok()?);
            let field = quote(String::from_utf8(target.display_name.to_vec()).ok()?);
            columns.push(format!("{alias}.{field}"));
            if let Expr::Call { operands, .. } = expr {
                for arg in &**operands {
                    if arg.returns_set() {
                        calls.push(resolver.plan_term(None, sub, arg, true).ok()?);
                    } else if arg.depends_on_row() {
                        return None;
                    }
                }
            } else if !matches!(expr, Expr::Column(_)) {
                return None;
            }
        }
        if calls.is_empty() {
            return None;
        }
        Some(Self {
            outer: range,
            inner: Range::new(inner)?,
            key: name(first)?,
            columns,
            calls,
            alias,
            result,
            output: q
                .projection
                .iter()
                .map(|item| name(&item.expression))
                .collect::<Option<_>>()?,
            verbose,
        })
    }

    pub(super) fn render(self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        let (outer, plan, hashed) = match node {
            Node::Join {
                outer,
                inner: Inner::Query(plan),
                condition,
                method: plan::JoinMethod::NestedLoop { probe: None },
            } if condition.reuse == InnerReuse::Materialize
                && condition.output == plan::JoinOutput::Semi
                && condition.predicates.len() == 1 =>
            {
                (outer, plan, false)
            }
            Node::SubqueryFilter {
                outer,
                inner: Inner::Query(plan),
                test:
                    plan::SubqueryTest::Quantified {
                        membership: Some(_),
                        any: true,
                        ..
                    },
                predicates,
            } if predicates.is_empty() => (outer, plan, true),
            _ => return None,
        };
        let Node::Filter { input, predicates } = &plan.root else {
            return None;
        };
        let [filter] = predicates.as_slice() else {
            return None;
        };
        let scalar::PhysicalExprKind::NativeCompare(query::Comparison::Eq, _, a, b) = filter.kind()
        else {
            return None;
        };
        let first = self.columns.get(a.input_slot()?.0)?;
        let second = self.columns.get(b.input_slot()?.0)?;
        let Node::Projection { input, .. } = &**input else {
            return None;
        };
        let Node::ProjectSet { input, targets } = &**input else {
            return None;
        };
        let Node::Aggregate {
            input,
            keys,
            hashed: true,
            ..
        } = &**input
        else {
            return None;
        };
        let [key] = keys.as_slice() else { return None };
        let field = ordered::input_name(access, input, key.slot.0)?;
        let group = format!("{}.{}", quote(self.inner.alias.clone()), field);
        let mut calls = self.calls.into_iter();
        let expanded = targets
            .iter()
            .map(|target| {
                if target.returns_set() {
                    calls.next()
                } else {
                    target.input_slot().map(|_| group.clone())
                }
            })
            .collect::<Option<Vec<_>>>()?;
        if calls.next().is_some() {
            return None;
        }
        let mut tree = Tree {
            lines: vec![],
            pad: String::new(),
            verbose: self.verbose,
        };
        tree.node(
            if hashed {
                "Hash Semi Join"
            } else {
                "Nested Loop Semi Join"
            },
            &self.output,
        );
        tree.attr(
            if hashed { "Hash Cond" } else { "Join Filter" },
            &format!("({} = {first})", self.key),
        );
        tree.node(&self.outer.path(access, outer, self.verbose)?, &self.output);
        tree.pad.clear();
        tree.node(if hashed { "Hash" } else { "Materialize" }, &self.columns);
        tree.node(&format!("Subquery Scan on {}", self.alias), &self.columns);
        tree.attr("Filter", &format!("({first} = {second})"));
        tree.node("Result", &self.result);
        tree.node("ProjectSet", &expanded);
        tree.node("HashAggregate", std::slice::from_ref(&group));
        tree.attr("Group Key", &group);
        tree.node(
            &self.inner.scan(access, base(input)?, self.verbose)?,
            &[group],
        );
        Some(tree.lines)
    }
}

/// Labels for a width-preserving projection whose dead sublinks have been
/// replaced by typed nulls. Match each scan to its own physical binding.
pub(in crate::session::explain) struct Pruned {
    alias: String,
    output: Vec<String>,
    scan: Range,
    fields: Vec<String>,
    definitions: Vec<Option<(String, Range, Vec<String>)>>,
}

impl Pruned {
    pub(in crate::session::explain) fn capture(
        resolver: catalog::Resolver<'_, '_>, q: &Query<'_>,
    ) -> Option<Self> {
        let [entry @ RangeTableEntry::Derived { query, .. }] = q.relations.as_slice() else { return None };
        if !query.projection.iter().any(|item| matches!(&item.expression,
            Expr::Call { function: Function::Cast, operands, .. } if matches!(&**operands, [Expr::Null]))) {
            return None;
        }
        let columns = |q: &Query<'_>| q.projection.iter().map(|item|
            term(resolver, q, &item.expression)).collect::<Option<Vec<_>>>();
        let [source] = query.relations.as_slice() else { return None };
        let definitions = query.common_tables.iter().map(|def| {
            let [table] = def.query.relations.as_slice() else { return None };
            Some((quote(std::str::from_utf8(&def.name).ok()?.to_owned()),
                Range::new(table)?, columns(&def.query)?))
        }).collect();
        Some(Self {
            alias: quote(std::str::from_utf8(entry.visible_name()).ok()?.to_owned()),
            output: columns(q)?, scan: Range::new(source)?, fields: columns(query)?, definitions,
        })
    }

    pub(in crate::session::explain) fn render(
        self, access: &Access<'_>, plan: &crate::session::ReadPlan, verbose: bool,
    ) -> Option<Vec<String>> {
        let plans = plan.retained_ctes.as_ref()?;
        let Node::Projection { expressions: plan::Projection::Prefix(width), input } = plan.root() else {
            return None;
        };
        if *width != self.output.len() { return None; }
        let mut lines = vec![format!("Subquery Scan on {}", self.alias)];
        if verbose { lines.push(format!("  Output: {}", self.output.join(", "))); }
        lines.push(format!("  ->  {}", self.scan.scan(access, base(input)?, verbose)?));
        if verbose { lines.push(format!("        Output: {}", self.fields.join(", "))); }
        for (index, projection) in plans {
            let (name, range, fields) = self.definitions.get(*index)?.as_ref()?;
            lines.push(format!("        CTE {name}"));
            lines.push(format!("          ->  {}", range.scan(access, base(&projection.root)?, verbose)?));
            if verbose { lines.push(format!("                Output: {}", fields.join(", "))); }
        }
        Some(lines)
    }
}
