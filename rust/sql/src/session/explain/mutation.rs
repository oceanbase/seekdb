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

//! PostgreSQL text representation of a rewritten modification. Keep the
//! target, its OLD scan and any rule actions distinct: they may name the
//! same physical relation with different range aliases.
mod membership;
mod partition_exists;
mod singleton;
mod probes;
mod pair;
use pair::pair_tree;
mod insert;
pub(super) use insert::insert_json;
pub(in crate::session) mod view;
mod returning;
pub(in crate::session) use returning::ReturningSubplan;
mod assignment;
pub(in crate::session) use assignment::Assignment;

use super::{Access, Parameters, QueryRows, system_view};
use crate::{WriteKind, session::write::{PairJoin, WritePlan}, write::WriteView};
use catalog::{Relation, Resolver, TriggerEvent};
use crate::write::{ModifyTarget, TriggerView};
use error::Result;
use query::{ColumnRef, Comparison, Expr, Predicate};
use sql_types::postgres::identifier::quote;
use std::collections::BTreeMap;

fn ident(name: &[u8]) -> Result<String> {
    Ok(quote(std::str::from_utf8(name)?.to_owned()))
}

fn relation(table: &Relation, verbose: bool) -> String {
    let name = quote(table.name.clone());
    if verbose {
        let schema = if table.is_temporary() { "pg_temp".to_owned() } else { table.schema_name.to_string() };
        format!("{}.{name}", quote(schema))
    } else {
        name
    }
}

fn qualified(range: &str, field: String) -> String {
    if range.is_empty() {
        field
    } else {
        format!("{range}.{field}")
    }
}

// A storage locator is either the hidden integer or all declared key
// columns in key order. An append can expose only common locator fields.
pub(super) fn row_identity(table: &Relation, range: &str) -> Result<Vec<String>> {
    common_identity(table.leaves(), range)
}

fn common_identity(members: &[Relation], range: &str) -> Result<Vec<String>> {
    let key = |member: &Relation| -> Result<Vec<String>> {
        let codec = member.codec();
        codec.primary_slots().iter().map(|&slot| {
            let column = &codec.columns()[slot];
            let name = if member.has_rowid() && column.id == catalog_types::ROWID_COLUMN {
                catalog::ROWID_NAME.to_owned()
            } else {
                ident(&column.name)?
            };
            Ok(qualified(range, name))
        }).collect()
    };
    let Some((first, rest)) = members.split_first() else { return Ok(Vec::new()) };
    let fields = key(first)?;
    for member in rest {
        if key(member)? != fields { return Ok(Vec::new()); }
    }
    Ok(fields)
}

fn extend_fields(output: &mut Vec<String>, fields: impl IntoIterator<Item = String>) {
    for field in fields {
        if !output.contains(&field) { output.push(field); }
    }
}

fn fields(table: &Relation, range: &str) -> Result<BTreeMap<u64, String>> {
    table
        .codec()
        .columns()
        .iter()
        .map(|c| Ok((c.id, qualified(range, ident(&c.name)?))))
        .collect()
}

fn and(terms: &[String]) -> String {
    if terms.len() == 1 {
        terms[0].clone()
    } else {
        format!("({})", terms.join(" AND "))
    }
}

fn view_filters(layers: &[WriteView], skip: usize) -> Vec<Predicate> {
    let mut filters = Vec::new();
    for (i, view) in layers.iter().enumerate().skip(skip).rev() {
        for mut pred in view.filter.clone() {
            if i > 0 {
                pred.substitute_columns(&mut |var, _| {
                    WriteView::base_field(&layers[..i], var.catalog_id()?.0)
                });
            }
            filters.push(pred);
        }
    }
    // Index qualifications follow the rewrite order. Non-indexable
    // predicates must respect the security level of their defining view.
    filters.sort_by_key(|p| key_clause(p).is_none());
    filters
}

/// One input of a plan, with indents relative to the owning operation.
#[derive(Default)]
struct Tree(Vec<String>);

impl Tree {
    fn node(label: impl Into<String>) -> Self {
        Self(vec![label.into()])
    }

    fn detail(&mut self, line: impl AsRef<str>) {
        self.0.push(format!("  {}", line.as_ref()));
    }

    fn child(&mut self, child: Tree) {
        for (i, line) in child.0.into_iter().enumerate() {
            let lead = if i == 0 { "  ->  " } else { "      " };
            self.0.push(format!("{lead}{line}"));
        }
    }

    fn subplan(&mut self, title: &str, input: &Tree) {
        self.detail(title);
        for (i, line) in input.0.iter().enumerate() {
            let lead = if i == 0 { "    ->  " } else { "        " };
            self.0.push(format!("{lead}{line}"));
        }
    }

    fn rows(self) -> QueryRows {
        (
            super::columns(),
            self.0
                .into_iter()
                .map(|s| vec![system_view::text(s)])
                .collect(),
        )
    }
}

fn key_clause(p: &Predicate) -> Option<(u64, Comparison, &Expr)> {
    let Predicate::Compare {
        operator,
        left: Expr::Column(ColumnRef::Column(var)),
        right,
        ..
    } = p
    else {
        return None;
    };
    let op = codegen::key_comparison(*operator)?;
    if right.depends_on_row() || matches!(op, Comparison::Ne | Comparison::NullSafeEq) {
        return None;
    }
    Some((var.catalog_id()?.0, op, right))
}

// SQL field accessors on whole-row arguments can be reduced to a
// column after view expansion. Do not inline arbitrary function bodies.
fn accessor(expr: &Expr) -> Option<Expr> {
    let Expr::Call {
        sql: Some(function),
        operands,
        ..
    } = expr
    else {
        return None;
    };
    let [
        Expr::Call {
            function: query::Function::WholeRow(..),
            operands: fields,
            ..
        },
    ] = operands.as_ref()
    else {
        return None;
    };
    let query::FunctionBody::Expression(body) = &function.body else {
        return None;
    };
    let Expr::Call {
        function: query::Function::Field(index),
        ..
    } = body.as_ref()
    else {
        return None;
    };
    fields.get(*index).cloned()
}

fn equality(filters: &[Predicate], key: u64) -> Result<Predicate> {
    filters
        .iter()
        .find(|p| matches!(key_clause(p), Some((id, Comparison::Eq, _)) if id == key))
        .cloned()
        .ok_or_else(sql_error::unsupported)
}

fn render(
    resolver: Resolver<'_, '_>,
    names: &BTreeMap<u64, String>,
    params: &[String],
    p: &Predicate,
) -> Result<String> {
    Ok(resolver.write_term("", names, params, &Expr::Predicate(Box::new(p.clone())))?)
}

struct Scan {
    label: String,
    output: Vec<String>,
    index: Option<String>,
    equal: bool,
    keys: Vec<String>,
    filters: Vec<String>,
}

impl Scan {
    fn bind(
        resolver: Resolver<'_, '_>,
        table: &Relation,
        label: String,
        range: &str,
        predicates: &[Predicate],
    ) -> Result<Self> {
        let names = fields(table, range)?;
        let index = table.logical_indexes().filter(|i| !i.partial).find(|index| {
            predicates
                .iter()
                .filter_map(key_clause)
                .any(|(id, _, _)| id == index.column)
        });
        let mut scan = Self {
            label,
            output: vec![],
            index: index.as_ref().map(|i| ident(i.name)).transpose()?,
            equal: false,
            keys: vec![],
            filters: vec![],
        };
        for p in predicates {
            let term = render(resolver, &names, &[], p)?;
            if let Some((_, op, _)) =
                key_clause(p).filter(|(id, _, _)| index.as_ref().is_some_and(|i| *id == i.column))
            {
                scan.keys.push(term);
                scan.equal |= op == Comparison::Eq;
            } else {
                scan.filters.push(term);
            }
        }
        Ok(scan)
    }

    fn tree(self) -> Tree {
        let mut scan = Tree::node(match &self.index {
            Some(index) if self.equal => format!("Index Scan using {index} on {}", self.label),
            Some(_) => format!("Bitmap Heap Scan on {}", self.label),
            None => format!("Seq Scan on {}", self.label),
        });
        if !self.output.is_empty() {
            scan.detail(format!("Output: {}", self.output.join(", ")));
        }
        if self.index.is_some() {
            let label = if self.equal {
                "Index Cond"
            } else {
                "Recheck Cond"
            };
            scan.detail(format!("{label}: {}", and(&self.keys)));
        }
        if !self.filters.is_empty() {
            scan.detail(format!("Filter: {}", and(&self.filters)));
        }
        if let Some(index) = self.index.filter(|_| !self.equal) {
            let mut input = Tree::node(format!("Bitmap Index Scan on {index}"));
            input.detail(format!("Index Cond: {}", and(&self.keys)));
            scan.child(input);
        }
        scan
    }
}

fn assigned_value(
    resolver: Resolver<'_, '_>, range: &str, fields: &BTreeMap<u64, String>,
    oid: sql_types::Oid, expr: &Expr,
) -> Result<String> {
    use sql_types::Oid;
    if let Some(value) = crate::select::constant_value(expr) {
        if value.is_null() {
            return Ok(format!("NULL::{}", resolver.format_type(oid, None)?));
        }
        if matches!(oid, Oid::FLOAT4 | Oid::FLOAT8) {
            let number = if let Ok(Some(n)) = value.as_i64() {
                Some(n.to_string())
            } else {
                scalar::type_output(&value, oid).ok()
            };
            if let Some(number) = number {
                return Ok(format!("'{number}'::{}", oid.display_name()));
            }
        }
        if matches!(oid, Oid::INT8 | Oid::INT2 | Oid::INT4) {
            if let Ok(Some(n)) = value.as_i64() {
                return Ok(if oid == Oid::INT4 && n >= 0 { n.to_string() }
                    else { format!("'{n}'::{}", resolver.format_type(oid, None)?) });
            }
        }
        if oid == Oid::TEXT {
            if let Ok(Some(bytes)) = value.as_bytes() {
                let text = std::str::from_utf8(bytes)?.replace(char::from(39), "''");
                return Ok(format!("'{text}'::text"));
            }
        }
    }
    Ok(resolver.write_term(range, fields, &[], expr)?)
}

fn partial_value(
    resolver: Resolver<'_, '_>, range: &str, fields: &BTreeMap<u64, String>,
    name: &str, ty: &sql_types::SqlType, edits: &[sql_types::postgres::PartialAssignment<Expr>],
) -> Result<String> {
    use sql_types::postgres::{ArrayAxis, AssignmentStep};
    let term = |expr| Ok::<_, error::Error>(resolver.write_term(range, fields, &[], expr)?);
    // A FieldStore exposes its replacement values, while a subscript
    // assignment also has to show which element of its input gets edited.
    if ty.base_type().is_composite() {
        let mut values = edits.iter().map(|edit| {
            assigned_value(resolver, range, fields, edit.target.oid(), &edit.value)
        }).collect::<Result<Vec<_>>>()?;
        return Ok(if values.len() == 1 { values.remove(0) } else { format!("ROW({})", values.join(", ")) });
    }
    let mut out = name.to_owned();
    for (i, edit) in edits.iter().enumerate() {
        if i > 0 { out = format!("({out})"); }
        let mut current = ty.clone();
        for step in &edit.path {
            match step {
                AssignmentStep::Field { slot, .. } => {
                    let (field, next) = resolver.composite_fields(current.base_type().oid())?
                        .into_iter().nth(*slot).ok_or_else(sql_error::invalid_row)?;
                    out.push('.');
                    out.push_str(&quote(field));
                    current = next;
                }
                AssignmentStep::Element { index, .. } => {
                    out.push_str(&format!("[{}]", term(index)?));
                    current = element_type(resolver, &current)?;
                }
                AssignmentStep::Jsonb { bounds } => {
                    for bound in bounds { out.push_str(&format!("[{}]", term(bound)?)); }
                }
                AssignmentStep::Subscripts { spec, bounds, .. } => {
                    let mut keys = bounds.iter();
                    let mut key = || term(keys.next().ok_or_else(sql_error::invalid_row)?);
                    for axis in spec.axes() {
                        out.push('[');
                        if let ArrayAxis::Slice { lower, .. } = axis {
                            if *lower { out.push_str(&key()?); }
                            out.push(':');
                        }
                        if !matches!(axis, ArrayAxis::Slice { upper: false, .. }) {
                            out.push_str(&key()?);
                        }
                        out.push(']');
                    }
                    if !spec.is_slice() { current = element_type(resolver, &current)?; }
                }
            }
        }
        out.push_str(" := ");
        out.push_str(&assigned_value(resolver, range, fields, edit.target.oid(), &edit.value)?);
    }
    Ok(out)
}

fn element_type(resolver: Resolver<'_, '_>, ty: &sql_types::SqlType) -> Result<sql_types::SqlType> {
    let base = ty.base_type();
    if let Some(oid) = base.record_element() {
        resolver.domain_type(oid)?.or_else(|| sql_types::SqlType::composite(oid)).ok_or_else(sql_error::invalid_row)
    } else {
        Ok(base.oid().array_element().ok_or_else(sql_error::invalid_row)?.sql_type())
    }
}

fn conflict_params(resolver: Resolver<'_, '_>, plan: &WritePlan, table: &Relation) -> Result<Vec<String>> {
    let views = &plan.target.views;
    let params = if let Some(view) = views.last() {
        let names = fields(table, "excluded")?;
        view.metadata
            .columns
            .iter()
            .map(|c| {
                let expr = WriteView::base_field(views, c.id).ok_or_else(sql_error::unsupported)?;
                Ok(resolver.write_term("excluded", &names, &[], &expr)?)
            })
            .collect::<Result<Vec<_>>>()?
    } else {
        table
            .codec()
            .columns()
            .iter()
            .map(|c| Ok(qualified("excluded", ident(&c.name)?)))
            .collect::<Result<_>>()?
    };
    Ok(params)
}

fn exists_plan(
    access: &Access<'_>, plan: &WritePlan, table: &Relation, verbose: bool,
    exists: &crate::session::write::exists::Exists,
) -> Result<Tree> {
    use crate::session::write::exists::Path;
    let Some(id) = &exists.table else {
        let Path::Query(read) = &exists.path else { return Err(sql_error::invalid_row()) };
        return super::physical_lines(access, read, None).map(Tree);
    };
    let inner = access.resolve(id)?;
    let mut label = relation(&inner, verbose);
    if let Some(alias) = exists.alias.as_deref().filter(|a| *a != inner.name.as_bytes()) {
        label.push(' ');
        label.push_str(&ident(alias)?);
    }
    let (mut scan, property) = match &exists.path {
        Path::Prefix { index, .. } => {
            let key = inner.logical_indexes().find(|key| key.oid == *index).ok_or_else(sql_error::invalid_row)?;
            (Tree::node(format!("Index Only Scan using {} on {label}", ident(key.name)?)), "Index Cond")
        }
        Path::Query(_) => (Tree::node(format!("Seq Scan on {label}")), "Filter"),
    };
    if !exists.predicates.is_empty() {
        let resolver = access.resolver()?;
        let params = conflict_params(resolver, plan, table)?;
        let names = fields(&inner, "")?;
        let terms = exists.predicates.iter().map(|p| render(resolver, &names, &params, p))
            .collect::<Result<Vec<_>>>()?;
        scan.detail(format!("{property}: {}", and(&terms)));
    }
    Ok(scan)
}

struct ConflictInfo {
    action: &'static str,
    arbiters: Vec<String>,
    filter: Option<String>,
}

fn conflict(
    resolver: Resolver<'_, '_>,
    node: &parser::Node,
    plan: &WritePlan,
    table: &Relation,
) -> Result<Option<ConflictInfo>> {
    let Some((indexes, action, predicates)) = plan.conflict_terms() else {
        // Unqualified DO NOTHING is part of the insert operation itself.
        return Ok(node.on_conflict_do_nothing().then(|| ConflictInfo {
            action: "NOTHING", arbiters: Vec::new(), filter: None,
        }));
    };
    let arbiters = table
        .logical_indexes()
        .filter(|i| indexes.contains(&i.tablet))
        .map(|i| Ok(std::str::from_utf8(i.name)?.to_owned()))
        .collect::<Result<Vec<_>>>()?;
    let info = |filter| Ok(Some(ConflictInfo { action, arbiters, filter }));
    if plan.conflict_exists().is_some() {
        return info(Some("EXISTS(SubPlan exists_1)".to_owned()));
    }
    if predicates.is_empty() {
        return info(None);
    }
    let params = conflict_params(resolver, plan, table)?;
    // The bound record has lost the distinction between a reference to
    // the entire input tuple and an explicit ROW of its fields.
    let alias = node.insert_target_alias().map(ident).transpose()?.unwrap_or_else(|| quote(table.name.clone()));
    let names = fields(table, &alias)?;
    if let [Predicate::NullTest { operand: Expr::Call { function: query::Function::Record, operands, .. }, negated }] = predicates {
        let test = if *negated { "IS NOT NULL" } else { "IS NULL" };
        if let Some((subject, _)) = node.conflict_filter().and_then(parser::Node::null_test) {
            if matches!(subject.wildcard_path(), Some([row]) if row.as_text() == b"excluded") {
                return info(Some(format!("(excluded.* {test})")));
            }
            if subject.row_expression().is_some() && !operands.is_empty() {
                let terms = operands.iter().map(|value| {
                    let term = resolver.write_term("", &names, &params, value)?;
                    Ok(format!("({term} {test})"))
                }).collect::<Result<Vec<_>>>()?;
                return info(Some(and(&terms)));
            }
        }
    }
    let filter = predicates
        .iter()
        .map(|p| render(resolver, &names, &params, p))
        .collect::<Result<Vec<_>>>()?;
    info(Some(and(&filter)))
}

fn delete_rule(
    resolver: Resolver<'_, '_>, table: &Relation, plan: &WritePlan,
    join: &crate::write::DeleteRuleJoin, rule: &catalog::ViewRule, filters: &[Predicate], verbose: bool,
) -> Result<Tree> {
    let base = relation(table, verbose);
    let label = |range: &str| if range == table.name { base.clone() }
        else { format!("{base} {}", quote(range.to_owned())) };
    let dest = label(&join.target);
    let mut root = Tree::node(format!("Update on {}", if join.inherited { &base } else { &dest }));
    if verbose && !plan.output().is_empty() {
        root.detail(format!("Output: {}", plan.output().join(", ")));
    }
    if join.inherited { root.detail(format!("Update on {dest}")); }
    let mut nested = Tree::node("Nested Loop");
    let (predicate, index) = match &join.path {
        crate::write::DeleteRulePath::Materialize => (None, None),
        crate::write::DeleteRulePath::Point { value, index } => {
            let predicate = filters.iter().find(|p| matches!(key_clause(p),
                Some((id, Comparison::Eq, Expr::SignedInteger { value: bound, .. }))
                    if id == join.column && bound == value))
                .ok_or_else(sql_error::unsupported)?;
            (Some(predicate), index.as_ref())
        }
    };
    let scan = |range: &str| -> Result<Scan> {
        let alias = quote(range.to_owned());
        let names = fields(table, if verbose { &alias } else { "" })?;
        let index = index.map(|(name, _)| ident(name)).transpose()?;
        let terms = predicate.into_iter().map(|p| render(resolver, &names, &[], p)).collect::<Result<Vec<_>>>()?;
        let (keys, filters) = if index.is_some() { (terms, vec![]) } else { (vec![], terms) };
        Ok(Scan { label: label(range), output: Vec::new(), index, equal: true, keys, filters })
    };
    let mut target = scan(&join.target)?;
    let mut original = scan(&join.source)?;
    let alias = quote(join.source.clone());
    let names = fields(table, if verbose { &alias } else { "" })?;
    let mut consumed = false;
    for filter in filters {
        if !consumed && Some(filter) == predicate {
            consumed = true;
        } else {
            original.filters.push(render(resolver, &names, &[], filter)?);
        }
    }
    if verbose {
        let t = quote(join.target.clone());
        let s = quote(join.source.clone());
        let names = fields(table, &t)?;
        let mut output = Vec::new();
        let mut reads = std::collections::BTreeSet::new();
        for (id, value) in &rule.assignments {
            let column = table.codec().columns().iter().find(|c| c.id == *id).ok_or_else(sql_error::invalid_row)?;
            output.push(assigned_value(resolver, &t, &names, column.column_type.sql_type.oid(), value)?);
            value.read_columns(&mut reads);
        }
        target.output.extend(reads.iter().filter_map(|id| names.get(id).cloned()));
        let key = names.get(&join.column).ok_or_else(sql_error::invalid_row)?;
        let old_key = fields(table, &s)?.remove(&join.column).ok_or_else(sql_error::invalid_row)?;
        let source_key = row_identity(table, &s)?;
        let target_key = row_identity(table, &t)?;
        original.output.extend(source_key.iter().cloned());
        extend_fields(&mut original.output, [old_key]);
        if !join.inherited { extend_fields(&mut target.output, target_key.iter().cloned()); }
        if !target.output.contains(key) { target.output.push(key.clone()); }
        if join.inherited {
            target.output.push(format!("{t}.tableoid"));
            extend_fields(&mut target.output, target_key.iter().cloned());
            original.output.push(format!("{s}.tableoid"));
            output.extend(source_key);
            output.extend([format!("{s}.tableoid"), format!("{t}.tableoid")]);
            output.extend(target_key);
        } else {
            output.extend(target_key);
            output.extend(source_key);
        }
        nested.detail(format!("Output: {}", output.join(", ")));
    }
    if predicate.is_none() {
        let key = |alias: &str| fields(table, &quote(alias.to_owned()))?.remove(&join.column)
            .ok_or_else(sql_error::invalid_row);
        nested.detail(format!("Join Filter: ({} = {})", key(&join.source)?, key(&join.target)?));
        let mut buffer = Tree::node("Materialize");
        if verbose { buffer.detail(format!("Output: {}", original.output.join(", "))); }
        buffer.child(original.tree());
        nested.child(target.tree());
        nested.child(buffer);
    } else {
        nested.child(target.tree());
        nested.child(original.tree());
    }
    root.child(nested);
    Ok(root)
}

/// A trigger may issue any number of SQL commands. EXPLAIN describes
/// only the view scan that supplies OLD, never a guessed function body.
fn triggered(
    resolver: Resolver<'_, '_>,
    plan: &WritePlan,
    view: &TriggerView,
    command: &str,
    merge: bool,
    verbose: bool,
) -> Result<Tree> {
    if !merge && matches!(plan.target.kind, WriteKind::Update) && plan.join.is_none() {
        if let Some(join) = &view.join { return view::describe(resolver, plan, view, join, verbose); }
    }
    let alias = quote(view.name.clone());
    let label = if verbose {
        format!("{}.{alias}", ident(&view.metadata.schema)?)
    } else { alias.clone() };
    if !merge && matches!(plan.target.kind, WriteKind::Insert) {
        let mut root = Tree::node(format!("{command} on {label}"));
        root.child(Tree::node("Result"));
        return Ok(root);
    }
    let mut root = Tree::node(format!("{command} on {label} {alias}_1"));
    let mut scan = Tree::node(format!("Subquery Scan on {alias}"));
    let mut filters = view_filters(&plan.target.views, 0);
    if !merge && plan.join.is_none() {
        let terms = plan.target.terms.as_ref().ok_or_else(sql_error::invalid_row)?;
        filters.extend_from_slice(&terms.filter);
    }
    let fields = view.metadata.columns.iter()
        .map(|c| Ok((c.id, qualified(&alias, ident(&c.name)?))))
        .collect::<Result<BTreeMap<_, _>>>()?;
    if !filters.is_empty() {
        let terms = filters.iter().map(|p| render(resolver, &fields, &[], p)).collect::<Result<Vec<_>>>()?;
        scan.detail(format!("Filter: {}", and(&terms)));
    }
    let source = resolver.view_source(view.metadata.id)?;
    match source.relations.as_slice() {
        [] => scan.child(Tree::node("Result")),
        [query::RangeTableEntry::Table(r)] => {
            let base = resolver.stored_relation(r)?;
            if !base.is_view() {
                let table = base.open_for_scan()?;
                let range = if verbose { &table.name } else { "" };
                scan.child(Scan::bind(resolver, &table, relation(&table, verbose), range, &source.filter)?.tree());
            }
        }
        [query::RangeTableEntry::Generator { name, alias, .. }] => {
            scan.child(Tree::node(format!("Function Scan on {} {}", ident(name)?, ident(alias)?)));
        }
        _ => {}
    }
    root.child(joined(plan, &alias, scan, &filters)?);
    Ok(root)
}

pub(in crate::session) fn analyzed_merge(pair: &PairJoin) -> Result<QueryRows> {
    Ok(pair_tree(pair, false, true, &[], &[])?.rows())
}

pub(super) fn describe(
    access: &Access<'_>,
    query: crate::QuerySource<'_>,
    types: Parameters<'_>,
    verbose: bool,
) -> Result<QueryRows> {
    let mut query = query;
    query.settings.explain_write = true;
    let compile = |scope: &Access<'_>, part: crate::QuerySource<'_>, ranges: &[String]| {
        WritePlan::compile_scoped(scope, crate::WriteSource {
            node: part.node, settings: part.settings, source: part.source,
        }, types, ranges)
    };
    if !query.node.requires_cte_materialization() {
        let plan = compile(access, query, &[])?;
        return Ok(render_write(access, query, types, verbose, &plan, false, &[])?.rows());
    }
    // Bind the same namespaces as execution with empty results. Even an
    // unreferenced modifying definition is part of the statement plan.
    let mut definitions = Vec::new();
    let mut ranges = Vec::new();
    let common = crate::session::write::cte::walk_definitions(
        access, query, types, Default::default(), &[], |scope, part| {
            if part.node.as_query().is_some() {
                let resolver = scope.resolver()?;
                let analyzed = crate::select::analyze_select(
                    resolver, b"", part, crate::select::SelectPurpose::Execute(types), || Ok(scope),
                )?;
                let q = &analyzed.query;
                let output = q.projection.iter()
                    .map(|item| resolver.result_term(q, &item.expression))
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                let compiled = analyzed.plan(resolver)?;
                let mut input = compiled.root();
                use executor::plan::PhysicalNode;
                while let PhysicalNode::Projection { input: child, .. } = input { input = child; }
                if !matches!(input, PhysicalNode::OneRow) { return Err(sql_error::unsupported()); }
                let mut tree = Tree::node("Result");
                if verbose { tree.detail(format!("Output: {}", output.join(", "))); }
                definitions.push(tree);
                return Ok((compiled.columns().to_vec(), Vec::new()));
            }
            let plan = compile(scope, part, &ranges)?;
            let tree = render_write(scope, part, types, verbose, &plan, true, &[])?;
            if let ModifyTarget::Table(id) = &plan.target.table {
                ranges.push(scope.resolve(id)?.name.clone());
            }
            definitions.push(tree);
            Ok((plan.columns().to_vec(), Vec::new()))
        },
    )?;
    let scope = access.with_common(&common);
    let body = query.node.without_with_clause();
    let main = crate::QuerySource { node: &body, ..query };
    let plan = compile(&scope, main, &ranges)?;
    Ok(render_write(&scope, main, types, verbose, &plan, true, &definitions)?.rows())
}

fn render_write(
    access: &Access<'_>, query: crate::QuerySource<'_>, types: Parameters<'_>,
    verbose: bool, plan: &WritePlan, scoped: bool, definitions: &[Tree],
) -> Result<Tree> {
    let target = &plan.target;
    let terms = target.terms.as_deref().ok_or_else(sql_error::invalid_row)?;
    let resolver = access.resolver()?;
    let merge = query.node.merge_actions().is_some();
    let (command, event) = match target.kind {
        WriteKind::Update => ("Update", TriggerEvent::Update),
        WriteKind::Delete => ("Delete", TriggerEvent::Delete),
        WriteKind::Insert => ("Insert", TriggerEvent::Insert),
    };
    let command = if merge { "Merge" } else { command };
    let table = match &target.table {
        ModifyTarget::Table(id) => access.resolve(id)?,
        ModifyTarget::View(view) => return triggered(resolver, plan, view, command, merge, verbose),
    };
    if !merge
        && matches!(event, TriggerEvent::Delete)
        && target.views.is_empty()
        && terms.inheritance_range.is_none()
        && plan.output().is_empty()
        && target.delete_join.is_none()
        && target.delete_key.is_some()
    {
        return super::describe_delete(access, query, types).map(Tree);
    }
    if let (false, Some(names), Some(input)) = (verbose, &plan.semi, &plan.source) {
        if let Some(tree) = partition_exists::describe(access, &table, names, input.root()) {
            return Ok(tree);
        }
    }
    if let (Some(assignment), Some(input)) = (&plan.assignment, &plan.source) {
        if let Some(tree) = assignment.render(access, input.root(), command, verbose) {
            return Ok(tree);
        }
    }
    if query.node.merge_actions().is_some_and(|(_, rest)| rest.is_empty()) {
        if let (Some(terms), Some(input)) = (plan.join.as_ref().and_then(|j| j.probes.as_ref()), &plan.source) {
            if let Some(tree) = terms.render(access, input.root(), verbose) { return Ok(tree); }
        }
        if let Some(tree) = singleton::describe(access, &table, plan, verbose) {
            return Ok(tree);
        }
    }
    if let Some(pair) = &plan.pair {
        return pair_tree(pair, verbose, false, access.common, definitions);
    }
    let mut label = relation(&table, verbose);
    if let Some(alias) = query.node.insert_target_alias().filter(|_| plan.conflict_terms().is_some()) {
        label.push(' ');
        label.push_str(&ident(alias)?);
    }
    let name = quote(table.name.clone());
    let range = if verbose { name.as_str() } else { "" };
    if let Some(tree) = membership::describe(resolver, plan, &table, command, verbose)? {
        return Ok(tree);
    }
    let finish = |mut root: Tree| {
        for (i, subplan) in plan.returning_subplans().iter().enumerate() {
            root.subplan(&format!("SubPlan expr_{}", i + 1), &subplan.render(verbose));
        }
        Ok(root)
    };
    let mut root = Tree::node(format!("{command} on {label}"));
    let attrs = fields(&table, range)?;
    if verbose && !plan.output().is_empty() {
        root.detail(format!("Output: {}", plan.output().join(", ")));
    }
    if let Some(join) = plan.join.as_ref().filter(|j| j.common.is_some() && !plan.children.is_empty()) {
        if let Some(input) = join.inherited_delete(access, plan, &table, verbose, &mut root)? {
            for (cte, tree) in access.common.iter().zip(definitions) {
                root.subplan(&format!("CTE {}", ident(&cte.name)?), tree);
            }
            root.child(input);
            return finish(root);
        }
    }
    for (cte, tree) in access.common.iter().zip(definitions) {
        root.subplan(&format!("CTE {}", ident(&cte.name)?), tree);
    }
    if !merge && matches!(event, TriggerEvent::Insert) {
        if let Some(rule) = resolver.table_update_rule(table.oid(), event)? {
            let id = rule.key.ok_or_else(sql_error::invalid_row)?.0;
            let key = terms
                .values
                .iter()
                .find(|(column, _)| *column == id)
                .ok_or_else(sql_error::unsupported)?;
            let alias = quote(rule.exists_alias.ok_or_else(sql_error::invalid_row)?);
            let index = table
                .logical_indexes()
                .find(|i| i.primary && i.column == id)
                .ok_or_else(sql_error::unsupported)?;
            let index = ident(index.name)?;
            let value = resolver.write_term(range, &attrs, &[], &key.1)?;
            let field = attrs.get(&id).ok_or_else(sql_error::invalid_row)?;
            let condition = format!("Index Cond: ({field} = {value})");
            let mut probe = Tree::node(format!("Index Only Scan using {index} on {label} {alias}"));
            probe.detail(&condition);
            let mut update = Tree::node(format!("Update on {label}"));
            for (action, positive) in [(&mut root, false), (&mut update, true)] {
                action.subplan("InitPlan exists_1", &probe);
                let mut gate = Tree::node("Result");
                if positive {
                    gate.detail("One-Time Filter: (InitPlan exists_1).col1");
                    let mut scan = Tree::node(format!("Index Scan using {index} on {label}"));
                    scan.detail(&condition);
                    gate.child(scan);
                } else {
                    gate.detail("One-Time Filter: ((InitPlan exists_1).col1 IS NOT TRUE)");
                }
                action.child(gate);
            }
            root.0.push(String::new());
            root.0.extend(update.0);
            return finish(root);
        }
        if let Some(info) = conflict(resolver, query.node, plan, &table)? {
            root.detail(format!("Conflict Resolution: {}", info.action));
            if !info.arbiters.is_empty() {
                let names = info.arbiters.into_iter().map(quote).collect::<Vec<_>>();
                root.detail(format!("Conflict Arbiter Indexes: {}", names.join(", ")));
            }
            if let Some(filter) = info.filter {
                root.detail(format!("Conflict Filter: {filter}"));
            }
        }
        let multiple = terms.input_rows > 1;
        let mut input = Tree::node(if multiple { r#"Values Scan on "*VALUES*""# } else { "Result" });
        if verbose && terms.input_rows != 0 {
            let mut output = Vec::new();
            for (slot, column) in table.codec().columns().iter().enumerate() {
                if column.visibility != catalog_types::ColumnVisibility::Visible { continue; }
                let oid = column.column_type.sql_type.oid();
                let explicit = terms.values.iter().enumerate().find(|(_, (id, _))| *id == column.id);
                let term = match explicit {
                    Some((index, _)) if multiple => format!(r#""*VALUES*".column{}"#, index + 1),
                    Some((_, (_, value))) => assigned_value(resolver, range, &attrs, oid, value)?,
                    None => assigned_value(resolver, range, &attrs, oid, table.default_expression(slot).as_deref().unwrap_or(&Expr::Null))?,
                };
                output.push(term);
            }
            input.detail(format!("Output: {}", output.join(", ")));
        }
        root.child(input);
        if let Some(exists) = plan.conflict_exists() {
            root.subplan("SubPlan exists_1", &exists_plan(access, plan, &table, verbose, exists)?);
        }
        return finish(root);
    }
    let mut filters = view_filters(&target.views, 0);
    if plan.join.is_none() && !merge {
        for mut predicate in terms.filter.clone() {
            if let Predicate::Compare { left, .. } = &mut predicate {
                if let Some(column) = accessor(left) {
                    *left = column;
                }
            }
            filters.push(predicate);
        }
    }
    if let Some(rule) = resolver.table_update_rule(table.oid(), event)? {
        let join = target.delete_join.as_deref().ok_or_else(sql_error::unsupported)?;
        return finish(delete_rule(resolver, &table, plan, join, &rule, &filters, verbose)?);
    }
    if let Some(view) = target
        .views
        .first()
        .filter(|v| v.rule.as_ref().is_some_and(|r| r.instead))
    {
        let alias = quote(view.name.clone());
        let mut outer = view_filters(&target.views, 1);
        if !merge {
            outer.extend_from_slice(&terms.filter);
        }
        let child = format!("{label} {name}_1");
        let mut sub = Tree::node(format!("Subquery Scan on {alias}"));
        let names = fields(&table, &alias)?;
        let where_terms = outer
            .iter()
            .map(|p| render(resolver, &names, &[], p))
            .collect::<Result<Vec<_>>>()?;
        if !where_terms.is_empty() {
            sub.detail(format!("Filter: {}", and(&where_terms)));
        }
        sub.child(Scan::bind(resolver, &table, child, range, &view.filter)?.tree());
        let id = view
            .rule
            .as_ref()
            .and_then(|r| r.key)
            .ok_or_else(sql_error::unsupported)?
            .0;
        let mut join = Tree::node("Nested Loop");
        join.child(
            Scan::bind(resolver, &table, label, range, &[equality(&outer, id)?])?.tree(),
        );
        join.child(sub);
        root.child(join);
        return finish(root);
    }
    if let Some(join) = &plan.join {
        if let Some(value) = &join.value {
            let mut scan = Scan::bind(resolver, &table, label, range, &filters)?;
            let index = table
                .logical_indexes()
                .find(|idx| !idx.partial && idx.column == join.key);
            let term = format!("({} = {value})", join.left);
            if let Some(index) = index {
                scan.index = Some(ident(index.name)?);
                scan.equal = true;
                scan.keys.push(term);
            } else {
                scan.filters.push(term);
            }
            root.child(scan.tree());
            return finish(root);
        }
        if let Some(other) = &join.other {
            if !verbose && plan.children.is_empty() {
                if let Some(tree) = join.self_update(plan,&table) {
                    return finish(tree);
                }
            }
            let family = std::iter::once(Ok(table.clone()))
                .chain(plan.children.iter().map(|c| access.resolve(c.table.stored()?)))
                .collect::<Result<Vec<_>>>()?;
            for (i, member) in family.iter().enumerate().filter(|_| family.len() > 1) {
                root.detail(format!(
                    "{command} on {} {name}_{}",
                    relation(member, verbose),
                    i + 1
                ));
            }
            root.child(merge_join(
                &format!("{name}.{}", join.left),
                &join.right,
                append(&family, &name, verbose),
                append(other.leaves(), &quote(other.name.clone()), verbose),
            ));
            return finish(root);
        }
    }
    if let Some(parent) = terms.inheritance_range.as_deref().filter(|_| !merge && plan.source.is_none()) {
        let family = std::iter::once(Ok(table.clone()))
            .chain(plan.children.iter().map(|child| access.resolve(child.table.stored()?)))
            .collect::<Result<Vec<_>>>()?;
        let mut reads = std::collections::BTreeSet::new();
        for (_, expr) in &terms.values { expr.read_columns(&mut reads); }
        let mut scans = Vec::new();
        for (i, member) in family.iter().enumerate() {
            let alias = quote(format!("{parent}_{}", i + 1));
            let label = format!("{} {alias}", relation(member, verbose));
            root.detail(format!("{command} on {label}"));
            let mut scan = Tree::node(format!("Seq Scan on {label}"));
            let names = fields(&table, if verbose { &alias } else { "" })?;
            if verbose {
                let mut output = reads.iter().filter_map(|id| names.get(id).cloned()).collect::<Vec<_>>();
                output.push(format!("{alias}.tableoid"));
                extend_fields(&mut output, row_identity(member, &alias)?);
                scan.detail(format!("Output: {}", output.join(", ")));
            }
            if !filters.is_empty() {
                let predicates = filters.iter().map(|p| render(resolver, &names, &[], p)).collect::<Result<Vec<_>>>()?;
                scan.detail(format!("Filter: {}", and(&predicates)));
            }
            scans.push(scan);
        }
        let mut scan = if scans.len() == 1 {
            scans.pop().unwrap()
        } else {
            let mut append = Tree::node("Append");
            for scan in scans { append.child(scan); }
            append
        };
        // Assignments run above the member scans on the parent layout.
        if !terms.values.is_empty() {
            let mut projection = Tree::node("Result");
            if verbose {
                let alias = quote(if family.len() == 1 { format!("{parent}_1") } else { parent.to_owned() });
                let names = fields(&table, &alias)?;
                let mut output = Vec::new();
                for (id, expr) in &terms.values {
                    let column = table.codec().columns().iter().find(|c| c.id == *id).ok_or_else(sql_error::invalid_row)?;
                    output.push(assigned_value(resolver, &alias, &names, column.column_type.sql_type.oid(), expr)?);
                }
                output.push(format!("{alias}.tableoid"));
                output.extend(common_identity(&family, &alias)?);
                projection.detail(format!("Output: {}", output.join(", ")));
            }
            projection.child(scan);
            scan = projection;
        }
        root.child(scan);
        return finish(root);
    }
    if table.is_partitioned() && plan.source.is_none() && !merge && !table.leaves().is_empty() {
        // StatementRows visits each physical leaf in bound order. Predicates
        // and assignments use the root layout even for reordered children.
        let alias = binding::write_target(query.node).and_then(|t| t.source.alias)
            .map(|n| ident(n.as_text())).transpose()?;
        if let Some(alias) = &alias { root.0[0].push_str(&format!(" {alias}")); }
        let base = alias.as_deref().unwrap_or(&name);
        let mut scans = Tree::node("Append");
        for (i, leaf) in table.leaves().iter().enumerate() {
            let alias = format!("{base}_{}", i + 1);
            let label = format!("{} {alias}", relation(leaf, verbose));
            root.detail(format!("{command} on {label}"));
            let prefix = if verbose { alias.as_str() } else { "" };
            let names = fields(&table, prefix)?;
            let mut scan = Tree::node(format!("Seq Scan on {label}"));
            if verbose {
                let mut output = terms.values.iter().map(|(_, expr)| resolver.write_term(prefix, &names, &[], expr))
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                output.push(format!("{alias}.tableoid"));
                output.extend(row_identity(leaf, &alias)?);
                scan.detail(format!("Output: {}", output.join(", ")));
            }
            if !filters.is_empty() {
                let conditions = filters.iter().map(|p| render(resolver, &names, &[], p)).collect::<Result<Vec<_>>>()?;
                scan.detail(format!("Filter: {}", and(&conditions)));
            }
            scans.child(scan);
        }
        root.child(scans);
        return finish(root);
    }
    let mut scan = Scan::bind(resolver, &table, label, range, &filters)?;
    // A populated one-page heap cannot save a heap fetch by probing a
    // secondary index. Empty tables still have no observed page estimate.
    if scan.index.is_some() && table.is_temporary() && table.leaf().is_ok_and(|leaf|
        access.commands.is_some_and(|state| state.borrow().single_page(leaf.base.tablet)))
    {
        scan.index = None;
        scan.filters = filters.iter().map(|p| render(resolver, &attrs, &[], p)).collect::<Result<_>>()?;
    }
    if verbose {
        let qualify = scoped || plan.join.is_some() || !target.views.is_empty() || !plan.returning_subplans().is_empty();
        let prefix = if qualify { range } else { "" };
        let values = fields(&table, prefix)?;
        // The target list follows physical column order. Repeated edits of
        // one column retain their assignment order within that entry.
        for column in table.codec().columns() {
            let ty = &column.column_type.sql_type;
            if let Some((_, expr)) = terms.values.iter().find(|(id, _)| *id == column.id) {
                scan.output.push(assigned_value(resolver, prefix, &values, ty.oid(), expr)?);
            } else if let Some((_, edits)) = terms.partial.iter().find(|(id, _)| *id == column.id) {
                let name = values.get(&column.id).ok_or_else(sql_error::invalid_row)?;
                scan.output.push(partial_value(resolver, prefix, &values, name, ty, edits)?);
            }
        }
        scan.output.extend(row_identity(&table, if qualify { &name } else { "" })?);
    }
    root.child(joined(plan, &name, scan.tree(), &filters)?);
    finish(root)
}

/// Capture the equijoin before joined writes replace it with a locator
/// parameter. MERGE uses the union of the match classes of its arms.
pub(in crate::session) struct Join {
    key: u64,
    left: String,
    right: String,
    value: Option<String>,
    scan: String,
    other: Option<Relation>,
    self_ranges: Option<[String;2]>,
    common: Option<(usize, String, String)>,
    values: bool,
    probes: Option<Box<probes::Terms>>,
    pub(in crate::session) singleton: Option<(Vec<u8>, Vec<Predicate>)>,
    keep_target: bool,
    keep_source: bool,
}

impl Join {
    fn inherited_delete(
        &self, access: &Access<'_>, plan: &WritePlan, table: &Relation, verbose: bool, root: &mut Tree,
    ) -> Result<Option<Tree>> {
        use executor::plan::{PhysicalNode as Node, JoinMethod, Inner};
        let Some((slot, alias, parent)) = &self.common else { return Ok(None) };
        let Some(source) = &plan.source else { return Ok(None) };
        let mut node = source.root();
        while let Node::Projection { input, .. } | Node::Filter { input, .. } = node { node = input; }
        let Node::Join { method: JoinMethod::Hash { .. }, outer, inner: Inner::Table(id), .. } = node
            else { return Ok(None) };
        if id.common_slot() != Some(*slot) || !matches!(outer.as_ref(),
            Node::Scan { table: base, .. } if base.version.oid == table.oid()) { return Ok(None); }
        let mut append = Tree::node("Append");
        let family = std::iter::once(Ok(table.clone()))
            .chain(plan.children.iter().map(|member| access.resolve(member.table.stored()?)))
            .collect::<Result<Vec<_>>>()?;
        for (i, relation_table) in family.iter().enumerate() {
            let range = quote(format!("{parent}_{}", i + 1));
            let label = format!("{} {range}", relation(relation_table, verbose));
            root.detail(format!("Delete on {label}"));
            let mut member = Tree::node(format!("Seq Scan on {label}"));
            if verbose {
                let mut fields = vec![format!("{range}.{}", self.left), format!("{range}.tableoid")];
                extend_fields(&mut fields, row_identity(relation_table, &range)?);
                member.detail(format!("Output: {}", fields.join(", ")));
            }
            append.child(member);
        }
        let mut join = Tree::node("Hash Join");
        let mut hash = Tree::node("Hash");
        let mut scan = Tree::node(&self.scan);
        if verbose {
            let mut fields = vec![format!("{alias}.*"), format!("{parent}.tableoid")];
            fields.extend(common_identity(&family, parent)?);
            join.detail(format!("Output: {}", fields.join(", ")));
            let output = format!("Output: {alias}.*, {}", self.right);
            hash.detail(&output);
            scan.detail(&output);
        }
        join.detail(format!("Hash Cond: ({parent}.{} = {})", self.left, self.right));
        join.child(append);
        hash.child(scan);
        join.child(hash);
        Ok(Some(join))
    }

    pub(in crate::session) fn capture(
        access: &Access<'_>,
        resolver: Resolver<'_, '_>,
        q: &query::Query<'_>,
        target: &crate::CompiledWrite<crate::rows::BindingId>,
        missing_source: bool,
        on_terms: usize,
    ) -> Option<Self> {
        use query::RangeTableEntry as Entry;
        let insert = matches!(target.kind, WriteKind::Insert);
        let (target_slot, source_slot) = if insert { (1, 0) } else { (0, 1) };
        let source = q.relations.get(source_slot)?;
        let mut predicates = q.filter.iter().collect::<Vec<_>>();
        for (_, node) in &q.sources.nodes {
            if let query::Source::Join { conditions, .. } = node {
                predicates.extend(conditions);
            }
        }
        let (dest, src) = predicates.into_iter().find_map(|p| {
            let Predicate::Compare {
                operator,
                left: Expr::Column(ColumnRef::Column(l)),
                right: Expr::Column(ColumnRef::Column(r)),
                ..
            } = p
            else {
                return None;
            };
            if codegen::key_comparison(*operator) != Some(Comparison::Eq) {
                return None;
            }
            let pair = if l.relation.0 == target_slot {
                (l, r)
            } else {
                (r, l)
            };
            (pair.0.relation.0 == target_slot && pair.1.relation.0 == source_slot).then_some(pair)
        })?;
        let key = WriteView::base_id(&target.views, dest.catalog_id()?.0)?;
        let table;
        let columns = match &target.table {
            ModifyTarget::Table(id) => {
                table = access.resolve(id).ok()?;
                table.codec().columns()
            }
            ModifyTarget::View(view) => &view.metadata.columns,
        };
        let field = columns.iter().find(|c| c.id == key)?;
        let mut join = Self {
            key,
            left: ident(&field.name).ok()?,
            right: String::new(),
            value: None,
            scan: String::new(),
            other: None,
            self_ranges: None,
            common: None,
            values: false,
            probes: probes::Terms::capture(resolver, q, on_terms),
            singleton: None,
            keep_target: missing_source,
            keep_source: insert,
        };
        if let Entry::Table(r) = source {
            if r.id == catalog::Oid::INVALID && matches!(target.kind, WriteKind::Delete)
                && q.relations.len() == 2 && q.filter.len() == 1
            {
                let slot = usize::try_from(r.version.get().checked_sub(1)?).ok()?;
                let cte = access.common.get(slot)?;
                let pos = usize::try_from(src.catalog_id()?.0.checked_sub(1)?).ok()?;
                let alias = ident(source.visible_name()).ok()?;
                let name = ident(&cte.name).ok()?;
                join.scan = format!("CTE Scan on {name}");
                if alias != name { join.scan.push_str(&format!(" {alias}")); }
                join.right = format!("{alias}.{}", ident(&cte.columns.get(pos)?.name).ok()?);
                join.common = Some((slot, alias, ident(q.relations[target_slot].visible_name()).ok()?));
                return Some(join);
            }
            let other = resolver.stored_relation(r).ok()?.open_for_scan().ok()?;
            join.right = fields(&other, &ident(source.visible_name()).ok()?)
                .ok()?
                .remove(&src.catalog_id()?.0)?;
            if matches!(target.kind,WriteKind::Update) && q.relations.len()==2 && q.filter.len()==1
                && target.views.is_empty() && matches!(&q.relations[target_slot],Entry::Table(t) if t.id==r.id) {
                join.self_ranges=Some([ident(q.relations[target_slot].visible_name()).ok()?,ident(source.visible_name()).ok()?]);
            }
            join.other = Some(other);
            return Some(join);
        }
        let query::ColumnIdentity::Output(col) = src.identity else {
            return None;
        };
        let source = if let Entry::Derived { query, .. } = source {
            if let Some(query::SetOperation {
                input: query::SetInput::Values { rows, .. },
                ..
            }) = query.set.as_deref()
            {
                join.values(resolver, query.projection.len(), rows, col.0);
                return Some(join);
            }
            if query.options.values_list && query.relations.is_empty() {
                let cells = query
                    .projection
                    .iter()
                    .map(|t| t.expression.clone())
                    .collect::<Vec<_>>();
                join.values(resolver, cells.len(), &cells, col.0);
                return Some(join);
            }
            let [entry] = query.relations.as_slice() else {
                return None;
            };
            entry
        } else {
            source
        };
        match source {
            Entry::Generator {
                name,
                alias,
                columns,
                ..
            } => {
                let function = ident(name).ok()?;
                let range = ident(alias).ok()?;
                let column = ident(columns.first()?).ok()?;
                join.scan = format!("Function Scan on {function}");
                if range != function {
                    join.scan.push_str(&format!(" {range}"));
                }
                join.right = format!("{range}.{column}");
            }
            Entry::Values {
                column_types,
                cells,
                ..
            } => {
                join.values(resolver, column_types.len(), cells, col.0);
            }
            _ => return None,
        }
        Some(join)
    }

    fn values(&mut self, resolver: Resolver<'_, '_>, width: usize, cells: &[Expr], slot: usize) {
        self.values = true;
        if slot < width && cells.len() == width && !self.keep_source {
            self.value = resolver
                .write_term("", &BTreeMap::new(), &[], &cells[slot])
                .ok();
        }
        self.right = format!("\"*VALUES*\".column{}", slot + 1);
        self.scan = "Values Scan on \"*VALUES*\"".into();
    }

    pub(in crate::session) fn include(&mut self, other: &Join) {
        self.keep_target |= other.keep_target;
        self.keep_source |= other.keep_source;
    }
}

fn append(members: &[Relation], name: &str, verbose: bool) -> Tree {
    if let [table] = members {
        return Tree::node(format!("Seq Scan on {}", relation(table, verbose)));
    }
    let mut append = Tree::node("Append");
    for (i, member) in members.iter().enumerate() {
        append.child(Tree::node(format!(
            "Seq Scan on {} {name}_{}",
            relation(member, verbose),
            i + 1
        )));
    }
    append
}

fn merge_join(left: &str, right: &str, target: Tree, source: Tree) -> Tree {
    let mut join = Tree::node("Merge Join");
    join.detail(format!("Merge Cond: ({left} = {right})"));
    for (key, input) in [(left, target), (right, source)] {
        let mut sort = Tree::node("Sort");
        sort.detail(format!("Sort Key: {key}"));
        sort.child(input);
        join.child(sort);
    }
    join
}

fn joined(plan: &WritePlan, alias: &str, scan: Tree, filters: &[Predicate]) -> Result<Tree> {
    let Some(join) = &plan.join else {
        return Ok(scan);
    };
    let kind = match (join.keep_target, join.keep_source) {
        (false, false) if join.values => "Nested Loop",
        (false, false) => "Hash Join",
        (false, true) => "Hash Right Join",
        (true, false) => "Hash Left Join",
        (true, true) => "Hash Full Join",
    };
    let mut root = Tree::node(kind);
    let nested = kind == "Nested Loop";
    let label = if nested { "Join Filter" } else { "Hash Cond" };
    root.detail(format!("{label}: ({alias}.{} = {})", join.left, join.right));
    root.child(scan);
    let mut right = Tree::node(&join.scan);
    if !nested || filters.len() <= 1 {
        let mut build = Tree::node(if nested { "Materialize" } else { "Hash" });
        build.child(right);
        right = build;
    }
    root.child(right);
    Ok(root)
}

impl Join {
    /// Match the compiled source of the mutation. The separate locator
    /// lookup in the write action is not a user-specified restriction.
    fn self_update(&self, plan: &WritePlan, table: &Relation) -> Option<Tree> {
        use executor::plan::{
            Inner, InnerReuse, JoinMethod, PhysicalNode as Node, PrimaryKeySelection, PrimaryScan,
            ScanAccess,
        };
        let [dst, src] = self.self_ranges.as_ref()?;
        let name = relation(table, false);
        let label = |alias: &str| {
            if alias == name {
                name.clone()
            } else {
                format!("{name} {alias}")
            }
        };
        let mut input = plan.source.as_ref()?.root();
        while let Node::Projection { input: child, .. } = input {
            input = child
        }
        // The WHERE equality can be a recheck on the joined rows, or
        // reside in the loop itself. Both consume the same two inputs.
        let mut filters = 0;
        if let Node::Filter {
            input: child,
            predicates,
        } = input
        {
            filters = predicates.len();
            input = child;
        }
        let left = format!("{dst}.{}", self.left);
        let mut join = Tree::node("Nested Loop");
        let (outer, right) = match input {
            Node::IndexNestedLoopJoin(probe)
                if probe.suffix.is_none() && probe.inner.table.version.oid == table.oid() =>
            {
                let index = table
                    .logical_indexes()
                    .find(|idx| idx.oid == probe.inner.index)?;
                let field = self.right.strip_prefix(src)?.strip_prefix('.')?;
                let mut right = Tree::node(format!(
                    "Index Scan using {} on {}",
                    ident(index.name).ok()?,
                    label(src)
                ));
                right.detail(format!("Index Cond: ({field} = {left})"));
                (&*probe.outer, right)
            }
            Node::Join {
                outer,
                inner: Inner::Table(other),
                condition,
                method: JoinMethod::NestedLoop { probe: None },
            } if other.version.oid == table.oid()
                && condition.predicates.len() + filters == 1
                && !condition.lateral =>
            {
                join.detail(format!("Join Filter: ({left} = {})", self.right));
                let mut right = Tree::node(format!("Seq Scan on {}", label(src)));
                if condition.reuse == InnerReuse::Materialize {
                    let mut buffer = Tree::node("Materialize");
                    buffer.child(right);
                    right = buffer;
                }
                (&**outer, right)
            }
            _ => return None,
        };
        if !matches!(outer,Node::Scan{table:id,access:ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Full))} if id.version.oid==table.oid())
        {
            return None;
        }
        join.child(Tree::node(format!("Seq Scan on {}", label(dst))));
        join.child(right);
        let mut result = Tree::node(format!("Update on {}", label(dst)));
        result.child(join);
        Some(result)
    }
}
