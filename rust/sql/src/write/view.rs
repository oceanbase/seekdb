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

use super::WriteKind;
use catalog_types::Table;
use query::{Assignment, AssignmentValue, BoundWrite, CatalogColumnId, Expr};
use sql_error::{Diagnostic, SqlState};
use std::collections::BTreeSet;

/// The SQL command can differ from the operation on a particular row.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ViewCommand { Ordinary, Joined, Merge, Conflict, Copy }

/// One layer of an automatic view write. The caller's permissions refer to
/// this view's attribute numbers. Only after binding and checking those
/// numbers can we replace them with columns of the immediate source.
#[derive(Clone)]
pub(crate) struct WriteView {
    command: ViewCommand,
    pub rule: Option<catalog::ViewRule>,
    pub(crate) also: Option<Box<AlsoRule>>,
    pub(crate) oid: catalog::Oid,
    pub(crate) name: String,
    check: Option<catalog::ViewCheckOption>,
    pub metadata: Table,
    columns: Vec<catalog::ViewColumn>,
    pub(crate) filter: Vec<query::Predicate>,
    defaults: Vec<(usize, Expr)>,
    access: Option<catalog::ColumnAccess>,
}

fn locator_field(column: &catalog_types::Column) -> Expr {
    Expr::Column(query::ColumnRef::Column(query::Var {
        relation: query::RelationIndex(0),
        identity: query::ColumnIdentity::Catalog(CatalogColumnId(column.id)),
        column_type: column.column_type.clone(),
        width: column.width, generated: false,
    }))
}

/// Private fields of the target branch of a joined modification. A
/// physical target needs its locator. A view needs every attribute of
/// OLD, including those omitted by an outer automatically updatable view.
pub(crate) enum WriteInput {
    /// The joined source already returns the target primary key.
    Projected,
    Key { columns: Vec<catalog_types::Column>, inherited: bool },
    View(Table),
}

impl WriteInput {
    pub fn project(self, query: &mut query::Query<'_>) -> error::Result<()> {
        let target = query.relations.first_mut().ok_or_else(sql_error::invalid_row)?;
        match self {
            Self::Projected => {}
            Self::Key { columns, inherited } => {
                for (i, column) in columns.iter().enumerate() {
                    let key = query.projection.get_mut(i).ok_or_else(sql_error::invalid_row)?;
                    key.expression = Self::field(target, column, None)?;
                    key.sql_type = Some(column.column_type.sql_type.clone());
                }
                if inherited {
                    let mut column = columns.into_iter().next().ok_or_else(sql_error::invalid_row)?;
                    column.id = catalog::TABLE_OID_COLUMN;
                    column.column_type = binding::column_type(sql_types::Oid::OID.sql_type(), false)?;
                    let field = Self::field(target, &column, None)?;
                    query.projection.push(Self::entry(field));
                }
            }
            Self::View(table) => {
                for column in &table.columns {
                    let field = Self::field(target, column, Some(table.id))?;
                    query.projection.push(Self::entry(field));
                }
            }
        }
        Ok(())
    }

    fn entry(expression: Expr) -> query::TargetEntry<'static> {
        query::TargetEntry {
            sql_type: Some(expression.return_type().clone()), expression,
            source_name: Default::default(), original_name: None, display_name: Default::default(),
            from_star: false, explicit_alias: false, parameter_template: None,
        }
    }

    fn field(
        source: &mut query::RangeTableEntry<'_>,
        column: &catalog_types::Column,
        view: Option<catalog::Oid>,
    ) -> error::Result<Expr> {
        match source {
            query::RangeTableEntry::Table(_) if view.is_none() => Ok(locator_field(column)),
            query::RangeTableEntry::View { table, .. } if Some(table.id) == view => Ok(locator_field(column)),
            query::RangeTableEntry::View { query, .. } => {
                let [base] = &mut query.relations[..] else { return Err(sql_error::unsupported()) };
                let field = Self::field(base, column, view)?;
                query.projection.push(Self::entry(field));
                let mut output = column.clone();
                output.id = query.projection.len() as u64;
                Ok(locator_field(&output))
            }
            _ => Err(sql_error::unsupported()),
        }
    }
}

impl WriteView {
    pub fn denied(name: &str, kind: &WriteKind, detail: &str, command: ViewCommand) -> error::Error {
        let (verb, action, event) = match kind {
            WriteKind::Insert => ("insert into", "inserting into", "INSERT"),
            WriteKind::Update => ("update", "updating", "UPDATE"),
            WriteKind::Delete => ("delete from", "deleting from", "DELETE"),
        };
        let mut report = Diagnostic::error(
            SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
            format!(r#"cannot {verb} view "{name}""#),
        );
        report.detail = Some(detail.into());
        report.hint = Some(if command == ViewCommand::Merge {
            format!("To enable {action} the view using MERGE, provide an INSTEAD OF {event} trigger.")
        } else {
            format!("To enable {action} the view, provide an INSTEAD OF {event} trigger or an unconditional ON {event} DO INSTEAD rule.")
        });
        report.into()
    }

    pub fn new(
        view: &catalog::ResolvedRelation<'_, '_>,
        kind: &WriteKind,
        command: ViewCommand,
        mapping: catalog::ViewMapping,
        access: Option<catalog::ColumnAccess>,
        rule: Option<catalog::ViewRule>,
    ) -> error::Result<Self> {
        let metadata = binding::catalog::view_metadata(view)?;
        if metadata.columns.len() != mapping.columns.len() {
            return Err(catalog::Error::InvalidCatalog.into());
        }
        let defaults = if matches!(kind, WriteKind::Delete) {
            Vec::new()
        } else {
            view.view_defaults()?
                .into_iter()
                .enumerate()
                .filter_map(|(slot, value)| value.map(|v| (slot, v)))
                .collect()
        };
        Ok(Self {
            command,
            rule,
            also: None,
            oid: view.oid(),
            name: view.name().table.into(),
            check: view.view_check_option(),
            metadata,
            columns: mapping.columns,
            filter: mapping.filter,
            defaults,
            access,
        })
    }

    /// Match NEW keys before assigning action expressions. A field omitted
    /// by the caller still comes from the source view, not the destination
    /// row found by the possibly changed key.
    pub(crate) fn new_image_plans(
        &self,
        write: &parser::Node,
    ) -> error::Result<(parser::Node, parser::Node, usize)> {
        let rule = self.rule.as_ref().ok_or_else(sql_error::unsupported)?;
        let mut fields = Vec::new();
        for &(_, id) in &rule.new_keys {
            let column = self
                .metadata
                .columns
                .iter()
                .find(|c| c.id == id)
                .ok_or(catalog::Error::InvalidCatalog)?;
            fields.push(column.name.as_slice());
        }
        let width = fields.len();
        for column in &self.metadata.columns {
            if !fields.contains(&column.name.as_slice())
                && rule
                    .assignments
                    .iter()
                    .any(|(_, expr)| expr.references_column(query::CatalogColumnId(column.id)))
            {
                fields.push(column.name.as_slice());
            }
        }
        let (read, mutation) = write
            .new_image_plans(&fields, width)
            .ok_or_else(sql_error::unsupported)?;
        Ok((read, mutation, width))
    }

    /// Column IDs are local to a physical table. Rebind the bottom
    /// projection by inherited attribute identity, including its predicates.
    pub fn retarget(&mut self, leaf: &catalog::Relation) -> error::Result<()> {
        if self.rule.is_some() || self.also.is_some() { return Err(sql_error::unsupported()); }
        let map = |id| -> error::Result<u64> { Ok(leaf.leaf_ids(&[id])?[0]) };
        let mut invalid = false;
        let mut replace = |mut var: query::Var, level| {
            let id = var.catalog_id().and_then(|id| map(id.0).ok());
            invalid |= level != 0 || var.relation.0 != 0 || id.is_none();
            var.identity = query::ColumnIdentity::Catalog(CatalogColumnId(id?));
            Some(Expr::Column(query::ColumnRef::Column(var)))
        };
        for column in &mut self.columns {
            if let Ok(id) = column.target { column.target = Ok(map(id)?); }
            column.expression.substitute_columns(&mut replace);
        }
        for predicate in &mut self.filter { predicate.substitute_columns(&mut replace); }
        if invalid { return Err(sql_error::unsupported()); }
        // The parent plan already checked the original permission numbers.
        self.access = None;
        Ok(())
    }

    /// Extend the private mutation schema only. Propagate the source
    /// locator through each layer without adding it to the stored view.
    pub fn add_locator(&mut self, mut column: catalog_types::Column) -> catalog_types::Column {
        let expression = locator_field(&column);
        self.columns.push(catalog::ViewColumn {
            expression, target: Ok(column.id),
        });
        column.id = self.columns.len() as u64;
        self.metadata.columns.push(column.clone());
        column
    }

    /// Map one named output back through the underlying view chain.
    pub fn base_field(layers: &[Self], id: u64) -> Option<Expr> {
        let (outer, rest) = layers.split_last()?;
        let mut expr = outer.columns.get(id.checked_sub(1)? as usize)?.expression.clone();
        if !rest.is_empty() {
            let mut invalid = false;
            expr.substitute_columns(&mut |var, level| {
                let replacement = var.catalog_id().filter(|_| level == 0 && var.relation.0 == 0)
                    .and_then(|id| Self::base_field(rest, id.0));
                invalid |= replacement.is_none();
                replacement
            });
            if invalid { return None; }
        }
        Some(expr)
    }

    pub fn base_id(layers: &[Self], mut id: u64) -> Option<u64> {
        for layer in layers.iter().rev() {
            id = layer.columns.get(id.checked_sub(1)? as usize)?.target.ok()?;
        }
        Some(id)
    }

    pub fn target(&self, id: u64, insert: bool) -> error::Result<u64> {
        let slot = id.checked_sub(1).ok_or(catalog::Error::InvalidCatalog)? as usize;
        let field = self
            .columns
            .get(slot)
            .ok_or(catalog::Error::InvalidCatalog)?;
        match field.target {
            Ok(id) => Ok(id),
            Err(reason) => {
                let name = std::str::from_utf8(&self.metadata.columns[slot].name)?;
                let verb = match self.command {
                    ViewCommand::Merge => "merge into",
                    ViewCommand::Conflict | ViewCommand::Copy => "insert into",
                    ViewCommand::Ordinary if insert => "insert into",
                    ViewCommand::Ordinary | ViewCommand::Joined => "update",
                };
                let mut report = Diagnostic::error(
                    SqlState::FEATURE_NOT_SUPPORTED,
                    format!(r#"cannot {verb} column "{name}" of view "{}""#, self.name),
                );
                report.detail = Some(reason.into());
                Err(report.into())
            }
        }
    }

    pub(super) fn rule_image(&self, write: &BoundWrite) -> error::Result<Option<Box<super::RuleImage>>> {
        let Some(rule) = self.rule.as_ref().filter(|rule| rule.instead) else { return Ok(None) };
        let BoundWrite::Update(query::UpdateRows { assignments, .. }) = write else { return Ok(None) };
        if !matches!(rule.output, catalog::RuleOutput::New | catalog::RuleOutput::Old) {
            return Ok(None);
        }
        let mut image = super::RuleImage { view: self.oid, assignments: Vec::new() };
        if matches!(rule.output, catalog::RuleOutput::New) {
            for item in assignments {
                let id = item.column.0;
                let value = match &item.value {
                    AssignmentValue::Scalar(expr) => expr.clone(),
                    AssignmentValue::Default => self.default_value(id),
                    _ => return Err(sql_error::unsupported()),
                };
                image.assignments.push((id, value));
            }
        }
        Ok(Some(Box::new(image)))
    }

    fn rule_assignments(
        action: &catalog::ViewRule, destination: &Table, row: &[Assignment],
        insert: bool, calls: &mut BTreeSet<catalog::Oid>, missing: impl Fn(u64) -> Option<Expr>,
    ) -> error::Result<Vec<Assignment>> {
        // NEW contains the submitted value, the view default, or NULL
        // on INSERT. An unchanged UPDATE field comes from the OLD image.
        let mut result = Vec::new();
        for (id, expr) in &action.assignments {
            let column = destination.columns.iter().find(|c| c.id == *id)
                .ok_or(catalog::Error::InvalidCatalog)?;
            let mut expr = expr.clone();
            let mut invalid = false;
            expr.substitute_columns(&mut |var, level| {
                let id = var.catalog_id()?.0;
                if level != 0 || var.relation.0 != 0 { invalid = true; return None; }
                match row.iter().find(|a| a.column.0 == id).map(|a| &a.value) {
                    Some(AssignmentValue::Scalar(expr)) => Some(expr.clone()),
                    Some(AssignmentValue::Default) if !insert => Some(Expr::Null),
                    Some(AssignmentValue::Default) | None => missing(id),
                    _ => { invalid = true; None }
                }
            });
            if invalid { return Err(sql_error::unsupported()); }
            calls.extend(expr.called_functions());
            result.push(Assignment { column: CatalogColumnId(*id),
                target_type: column.column_type.sql_type.clone(), value: AssignmentValue::Scalar(expr) });
        }
        Ok(result)
    }

    pub(super) fn compile_also(
        &self, resolver: catalog::Resolver<'_, '_>, write: &BoundWrite,
        terms: Option<&mut super::WriteTerms>,
    ) -> error::Result<Option<(catalog::Relation, super::WriteOperation)>> {
        self.also.as_ref().map(|rule| rule.compile(resolver, write, terms, |id| Some(self.default_value(id)))).transpose()
    }

    fn default_value(&self, id: u64) -> Expr {
        self.defaults.iter().find(|(slot, _)| self.metadata.columns[*slot].id == id)
            .map_or(Expr::Null, |(_, default)| default.clone())
    }

    fn assignments(
        &self,
        destination: &Table,
        row: &mut Vec<Assignment>,
        insert: bool,
        calls: &mut BTreeSet<catalog::Oid>,
    ) -> error::Result<()> {
        for (slot, expr) in &self.defaults {
            let column = &self.metadata.columns[*slot];
            match row.iter_mut().find(|a| a.column.0 == column.id) {
                Some(item) if matches!(item.value, AssignmentValue::Default) => {
                    item.value = AssignmentValue::Scalar(expr.clone());
                }
                None if insert => row.push(Assignment {
                    column: CatalogColumnId(column.id),
                    target_type: column.column_type.sql_type.clone(),
                    value: AssignmentValue::Scalar(expr.clone()),
                }),
                _ => continue,
            }
            calls.extend(expr.called_functions());
        }

        if let Some(action) = self.rule.as_ref().filter(|a| a.instead) {
            if !action.new_keys.is_empty() && self.command != ViewCommand::Joined {
                return Err(sql_error::unsupported());
            }
            *row = Self::rule_assignments(action, destination, row, insert, calls, |id| {
                if insert { Some(self.default_value(id)) }
                else { Some(self.columns.get(id as usize - 1)?.expression.clone()) }
            })?;
            return Ok(());
        }
        let mut assigned = BTreeSet::new();
        for assignment in row {
            let id = self.target(assignment.column.0, insert)?;
            if !assigned.insert(id) {
                return Err(super::duplicate_assignment(destination, id));
            }
            // UPDATE resolves DEFAULT on the named view. INSERT leaves an
            // unresolved default for the next layer, including identities.
            if !insert && matches!(assignment.value, AssignmentValue::Default) {
                assignment.value = AssignmentValue::Scalar(Expr::Null);
            }
            let column = destination
                .columns
                .iter()
                .find(|c| c.id == id)
                .ok_or(catalog::Error::InvalidCatalog)?;
            if column.generated && !matches!(assignment.value, AssignmentValue::Default) {
                return Err(sql_error::generated_column(&column.name, insert).into());
            }
            assignment.column = CatalogColumnId(id);
        }
        Ok(())
    }

    pub(super) fn project(
        &self,
        resolver: catalog::Resolver<'_, '_>,
        destination: &Table,
        write: &mut BoundWrite,
        checks: &mut ViewChecks,
        mut visibility: Option<&mut ViewChecks>,
    ) -> error::Result<()> {
        let mut calls = BTreeSet::new();
        let mut invalid = false;
        let mut replace = |var: query::Var, levels: usize| {
            let field = var
                .catalog_id()
                .and_then(|id| id.0.checked_sub(1))
                .and_then(|slot| self.columns.get(slot as usize))
                .filter(|_| levels == 0 && var.relation.0 == 0);
            let Some(field) = field else {
                invalid = true;
                return None;
            };
            calls.extend(field.expression.called_functions());
            Some(field.expression.clone())
        };
        for (_, conditions) in checks.pending.iter_mut()
            .chain(visibility.iter_mut().flat_map(|checks| &mut checks.pending)) {
            for expr in conditions {
                expr.substitute_columns(&mut replace);
            }
        }
        if !matches!(write, BoundWrite::Insert(_)) {
            let filter = match write {
                BoundWrite::Update(query::UpdateRows {
                    assignments,
                    filter,
                }) => {
                    for assignment in assignments {
                        for expr in assignment.value.expressions_mut() {
                            expr.substitute_columns(&mut replace);
                        }
                    }
                    filter
                }
                BoundWrite::Delete(query::DeleteRows { filter }) => filter,
                BoundWrite::Insert(_) => unreachable!(),
            };
            for predicate in filter.iter_mut() {
                predicate.substitute_columns(&mut replace);
            }
        }
        if invalid {
            return Err(sql_error::unsupported());
        }
        if self.rule.as_ref().is_some_and(|a| a.instead) {
            checks.pending.clear();
            checks.cascade = false;
        } else if !matches!(write, BoundWrite::Delete(_)) {
            checks.cascade |= self.check == Some(catalog::ViewCheckOption::Cascaded);
            if (checks.cascade || self.check.is_some()) && !self.filter.is_empty() {
                let conditions = self
                    .filter
                    .iter()
                    .cloned()
                    .map(|p| Expr::Predicate(Box::new(p)))
                    .collect();
                checks.pending.push((self.name.clone(), conditions));
            }
        }
        match write {
            BoundWrite::Insert(query::InsertValues { rows, .. }) => {
                for row in rows {
                    self.assignments(destination, row, true, &mut calls)?;
                }
            }
            BoundWrite::Update(query::UpdateRows { filter, .. }) | BoundWrite::Delete(query::DeleteRows { filter }) => {
                for predicate in &self.filter {
                    predicate.for_each_child(|expr| {
                        calls.extend(expr.called_functions());
                    });
                }
                if let Some(visibility) = visibility {
                    // An arbiter probe must find the conflict even if a view hides it.
                    // Check each layer before running the conflict action's WHERE.
                    let conditions = self.filter.iter().cloned()
                        .map(|p| Expr::Predicate(Box::new(p))).collect();
                    visibility.pending.push((self.name.clone(), conditions));
                } else if !matches!(self.command, ViewCommand::Merge | ViewCommand::Joined) {
                    // A join already selected these rows through the target
                    // view. Rechecking would execute volatile predicates twice.
                    let barrier = resolver.security_barrier(self.oid)?;
                    let mut later = Vec::new();
                    filter.retain(|p| {
                        if optimizer::query_optimizer::inexpensive_filter(p, barrier) { return true; }
                        later.push(p.clone());
                        false
                    });
                    filter.extend(self.filter.iter().cloned());
                    filter.extend(later);
                }
                if let Some((_, old)) = self.rule.as_ref().and_then(|a| a.key) {
                    let operand = self.columns.get(old as usize - 1)
                        .ok_or(catalog::Error::InvalidCatalog)?.expression.clone();
                    filter.push(query::Predicate::NullTest { row_width: None, operand, negated: true });
                }
                if let BoundWrite::Update(query::UpdateRows { assignments, .. }) = write {
                    self.assignments(destination, assignments, false, &mut calls)?;
                }
            }
        }
        if let Some(access) = &self.access {
            super::check_write_columns(access, write, destination)?;
        }
        for oid in calls {
            resolver.require_execute(oid)?;
        }
        Ok(())
    }
}

/// Traverse the view chain from the named target to the base. A cascaded
/// option also covers lower views without an option or a local predicate.
#[derive(Default)]
pub(super) struct ViewChecks {
    cascade: bool,
    pending: Vec<(String, Vec<Expr>)>,
}

pub(crate) struct ViewCheck {
    pub name: String,
    pub(crate) conditions: Vec<std::sync::Arc<physical_expr::PhysicalExpr>>,
}

impl ViewCheck {
    pub fn accepts(
        &self,
        row: &[values::ScalarValue],
        eval: physical_expr::EvalContext<'_>,
    ) -> error::Result<bool> {
        for condition in &self.conditions {
            // Unlike a table CHECK, membership in a view requires TRUE.
            let result = condition.evaluate_with_context(row, eval)?;
            if result.truth().map_err(physical_expr::Error::from)? != values::Truth::True {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

impl ViewChecks {
    pub(super) fn compile(
        self,
        columns: &[super::WriteColumn],
        virtuals: &query::VirtualColumns,
        resolver: catalog::Resolver<'_, '_>,
    ) -> error::Result<Vec<ViewCheck>> {
        if self.pending.is_empty() {
            return Ok(Vec::new());
        }
        let slots: Vec<_> = columns.iter().map(|c| c.id).collect();
        // PostgreSQL reports the innermost failing view first.
        self.pending
            .into_iter()
            .rev()
            .map(|(name, expressions)| {
                let conditions = expressions
                    .into_iter()
                    .map(|mut expr| {
                        virtuals.expand_row(&mut expr);
                        for oid in expr.called_functions() {
                            resolver.require_execute(oid)?;
                        }
                        Ok(plan_builder::build_session_expression(&expr, &slots)?)
                    })
                    .collect::<error::Result<_>>()?;
                Ok(ViewCheck { name, conditions })
            })
            .collect()
    }
}

/// A DO ALSO INSERT consumes its own copy of the submitted view tuple.
/// This applies to both automatically writable and trigger-backed views.
#[derive(Clone)]
pub(crate) struct AlsoRule {
    pub target: catalog::Relation,
    pub action: catalog::ViewRule,
}

impl AlsoRule {
    pub(super) fn compile(
        &self, resolver: catalog::Resolver<'_, '_>, write: &BoundWrite,
        terms: Option<&mut super::WriteTerms>,
        default: impl Fn(u64) -> Option<Expr>,
    ) -> error::Result<(catalog::Relation, super::WriteOperation)> {
        let table = &self.target;
        let BoundWrite::Insert(query::InsertValues { rows, .. }) = write else { return Err(sql_error::unsupported()) };
        let mut terms = terms;
        let time = terms.as_deref().and_then(|t| t.rule_time.as_ref())
            .filter(|t| t.summary).map(|_| std::time::Instant::now());
        if let Some(terms) = terms.as_deref_mut().filter(|_| rows.len() > 1) {
            // Preserve the VALUES positions for supplied columns. Resolve
            // omitted NEW fields with the same defaults as the actual write.
            let columns: Vec<_> = rows[0].iter().map(|a| a.column.0).collect();
            let mut assignments = self.action.assignments.clone();
            for (_, expr) in &mut assignments {
                expr.substitute_columns(&mut |var, level| {
                    let id = var.catalog_id()?.0;
                    if level == 0 && !columns.contains(&id) { default(id) } else { None }
                });
            }
            terms.also_values.push(super::RuleValues { columns, assignments });
        }
        let metadata = table.metadata();
        let mut calls = BTreeSet::new();
        let rows = rows.iter().map(|row| WriteView::rule_assignments(&self.action, &metadata, row, true, &mut calls, &default))
            .collect::<error::Result<Vec<_>>>()?;
        for oid in calls { resolver.require_execute(oid)?; }
        let write = BoundWrite::Insert(query::InsertValues { rows, on_conflict_do_nothing: false });
        let columns = crate::rows::write_columns(table);
        let plan = crate::write::plan_write(write, &columns)?;
        super::check_default_privileges(resolver, &columns)?;
        if let (Some(start), Some(times)) = (time, terms.and_then(|t| t.rule_time.as_mut())) {
            times.products.push(start.elapsed());
        }
        Ok((table.clone(), plan.operation))
    }
}
