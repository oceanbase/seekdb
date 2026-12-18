// Copyright (c) 2025 OceanBase.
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

use error::transaction::Failure as TxFailure;
use std::io;

use values::ScalarValue;
use std::time::{Duration, Instant};

use engine::Isolation;
use executor::{ExecContext, WriteBatch};
use variables::{Key, Value as Setting};

use super::{compile_write, Reply, Session};
use crate::rows::{Access, Writer};

use super::trigger::{AfterQueue, StatementEvents, Target};
use crate::write::{ModifyTarget, WriteInput};

mod rule;
use rule::RuleScope;
mod view;
pub(super) use view::ViewRows;
mod conflict;
pub(super) mod cte;
mod commands;
use conflict::Conflict;

/// When a query feeds a write it owns the user parameters. Projected rows
/// feed separate internal slots of the target's assignment plan.
pub(super) struct WritePlan {
    pub(super) join: Option<super::explain::mutation::Join>,
    pub(super) target: crate::CompiledWrite<crate::rows::BindingId>,
    source: Option<super::ReadPlan>,
    actions: Vec<WritePlan>,
    key_width: usize,
    conflict: Option<Conflict>,
    returning: Option<Returning>,
    pub(super) children: Vec<crate::CompiledWrite<crate::rows::BindingId>>,
}

/// Bound outer parameters are also used by RETURNING. A row from an
/// INSERT SELECT supplies separate internal assignment parameters.
#[derive(Clone, Copy, Default)]
struct MutationInput<'a> {
    parameters: &'a [ScalarValue],
    batch: WriteBatch<'a>,
    source: Option<&'a [ScalarValue]>,
}

/// All branches share a statement snapshot and a single set of target
/// identities. A second match is an error even if it took a different arm.
#[derive(Default)]
struct MergeRows {
    seen: std::collections::HashSet<Vec<u8>>,
    locators: Vec<[u8; 8]>,
}

impl MergeRows {
    fn restore_scan_order(self, output: &mut Option<super::QueryRows>) -> error::Result<()> {
        let Some((_, rows)) = output else { return Ok(()) };
        // An anti join and an inner join consume disjoint subsets of the
        // target heap. Interleave those images by their original position
        // and leave the subsequent source-only inserts in their own order.
        let count = self.locators.len();
        if count > rows.len() { return Err(sql_error::invalid_row()); }
        if !self.locators.is_sorted() {
            let mut target = self.locators.into_iter().zip(rows.drain(..count)).collect::<Vec<_>>();
            target.sort_unstable_by_key(|(key, _)| *key);
            rows.splice(..0, target.into_iter().map(|(_, row)| row));
        }
        Ok(())
    }
}

struct Returning {
    output: Vec<query::Expr>,
    needs_xmin: bool,
    images: bool,
    source_width: usize,
    columns: Vec<crate::SelectColumn>,
    projection: ReturningProjection,
}

enum ReturningProjection {
    Row(Vec<std::sync::Arc<scalar::PhysicalExpr>>),
    Query(Box<super::ReadPlan>),
}

struct WriteResult {
    reply: Reply,
    settings: Option<Box<variables::SessionSettings>>,
    returned: Option<super::QueryRows>,
}

// Sending rows before commit would expose failed retries. Resolve symbolic
// OIDs while the final statement still holds its relation locks.
fn returning_labels(
    access: &Access<'_>,
    returned: Option<&super::QueryRows>,
) -> error::Result<std::collections::BTreeMap<(sql_types::Oid, u32), String>> {
    use sql_types::Oid;
    let mut labels = std::collections::BTreeMap::new();
    let Some((columns, rows)) = returned else { return Ok(labels) };
    let mut save = |kind, id| -> error::Result<()> {
        if let std::collections::btree_map::Entry::Vacant(entry) = labels.entry((kind, id)) {
            entry.insert(access.resolver()?.object_name(kind, catalog::Oid(id))?);
        }
        Ok(())
    };
    for (slot, column) in columns.iter().enumerate() {
        let Some(kind) = column.descriptor.sql_type.builtin() else { continue };
        match kind {
            Oid::REGCLASS | Oid::REGTYPE | Oid::REGROLE | Oid::REGNAMESPACE | Oid::REGPROC
            | Oid::REGPROCEDURE | Oid::REGOPERATOR => {
                for row in rows {
                    if let Some(id) = row[slot].as_i64().map_err(scalar::Error::from)? {
                        save(kind, id.try_into().map_err(|_| sql_error::invalid_row())?)?;
                    }
                }
            }
            Oid::REGCLASS_ARRAY => {
                for row in rows {
                    if let Some(bytes) = row[slot].as_bytes().map_err(scalar::Error::from)? {
                        let array = sql_types::postgres::Array::parse(std::str::from_utf8(bytes)?, kind)
                            .ok_or_else(sql_error::invalid_row)?;
                        for id in array.elements.iter().flatten() {
                            save(Oid::REGCLASS, id.parse().map_err(|_| sql_error::invalid_row())?)?;
                        }
                    }
                }
            }
            _ => {}
        }
    }
    Ok(labels)
}

fn guard_image(expr: query::Expr, slot: usize) -> query::Expr {
    let flag = query::Var {
        relation: query::RelationIndex(0),
        identity: query::ColumnIdentity::Output(query::OutputOrdinal(slot)),
        column_type: sql_types::ColumnDesc { sql_type: sql_types::Oid::INT4.sql_type(), nullable: true },
        generated: false, width: catalog_types::ColumnWidth::Default,
    };
    query::Expr::Call {
        function: query::Function::NullExtend, sql: None, return_type: expr.return_type().clone(),
        operands: Box::new([query::Expr::Column(query::ColumnRef::Column(flag)), expr]), nullable: true,
    }
}

/// Translate output fields of nested views to the final base-row image.
/// The write already applied the view filters. Reapplying them here would
/// hide rows that were just updated out of the view.
fn returned_field(
    source: &query::RangeTableEntry<'_>, var: query::Var, stop: Option<catalog::Oid>,
    rule: Option<&crate::write::RuleImage>,
) -> Option<query::Expr> {
    use query::{ColumnRef, Expr, RangeTableEntry};
    let RangeTableEntry::View { query, table } = source else {
        return Some(Expr::Column(ColumnRef::Column(var)));
    };
    if stop == Some(table.id) {
        return Some(Expr::Column(ColumnRef::Column(var)));
    }
    let [base] = query.relations.as_slice() else { return None };
    let id = var.catalog_id()?.0;
    // The right side of each SET reads OLD, never another SET expression.
    let assignment = rule.filter(|r| r.view == table.id)
        .and_then(|r| r.assignments.iter().find(|(column, _)| *column == id));
    let (mut field, input, remaining) = if let Some((_, expr)) = assignment {
        (expr.clone(), source, None)
    } else {
        let index = usize::try_from(id).ok()?.checked_sub(1)?;
        (query.scalar_projection(index)?, base, rule)
    };
    let mut invalid = false;
    field.substitute_columns(&mut |mut child, level| {
        let result = if level == 0 && child.relation.0 == 0 {
            child.relation = var.relation;
            returned_field(input, child, stop, remaining)
        } else { None };
        invalid |= result.is_none();
        result
    });
    (!invalid).then_some(field)
}

impl Returning {
    fn bind(
        access: &Access<'_>, query: crate::QuerySource<'_>, types: binding::state::Parameters<'_>,
        target: &crate::CompiledWrite<crate::rows::BindingId>, inputs: &mut Vec<query::TargetEntry<'_>>,
        missing_source: bool,
    ) -> error::Result<Self> {
        let kind = &target.kind;
        let (mut slots, stop): (Vec<_>, _) = match &target.table {
            ModifyTarget::Table(id) => (access.resolve(id)?.codec().columns().iter().map(|c| c.id).collect(), None),
            ModifyTarget::View(view) => (view.metadata.columns.iter().map(|c| c.id).collect(), Some(view.metadata.id)),
        };
        let image_width = slots.len();
        let purpose = if matches!(kind, crate::WriteKind::Insert) {
            slots.push(catalog::XMAX_COLUMN);
            crate::select::SelectPurpose::InsertReturning(types)
        } else {
            crate::select::SelectPurpose::Execute(types)
        };
        let images = query.node.as_query().into_iter().flat_map(|q| q.sources())
            .filter_map(|table| table.returning_image()).collect::<Vec<_>>();
        let mut analyzed = crate::select::analyze_select(access.resolver()?, b"", query, purpose, || Ok(access))?;
        // RETURNING expressions run on captured row images. Lift singleton
        // subqueries before planning so the scan planner never has to reopen
        // an outer image inside a nested VALUES relation.
        if !images.is_empty() && !analyzed.query.subqueries.is_empty() {
            let lifted = (0..analyzed.query.projection.len())
                .map(|slot| analyzed.query.scalar_projection(slot)).collect::<Option<Vec<_>>>();
            if let Some(lifted) = lifted {
                for (target, expr) in analyzed.query.projection.iter_mut().zip(lifted) {
                    target.expression = expr;
                }
                analyzed.query.subqueries.clear();
            }
        }
        slots.extend([catalog::XMIN_COLUMN, catalog::TABLE_OID_COLUMN]);
        let image_start = slots.len();
        if !images.is_empty() {
            // The final two slots distinguish an absent image from a row
            // whose user columns all happen to be NULL.
            slots.resize(image_start + image_width * 2 + 2, 0);
        }
        let target_width = slots.len();
        let mut needs_xmin = false;
        let mut captured = Vec::new();
        let mut expressions = Vec::new();
        let explain = query.settings.explain_write;
        let mut output = Vec::new();
        let mut needs_query = false;
        let mut read = crate::select::plan_observing_rewrite(access.resolver()?, analyzed, crate::select::ScanParameters::Execute(&[]), |query| {
            if query.grouping.is_some() || query.relations.is_empty() {
                return Err(sql_error::unsupported());
            }
            needs_query = !query.subqueries.is_empty() &&
                (0..query.projection.len()).any(|i| query.scalar_projection(i).is_none());
            if !images.is_empty() && needs_query { return Err(sql_error::unsupported()); }
            if needs_query {
                needs_xmin = true;
                return Ok(());
            }
            for index in 0..query.projection.len() {
                let mut expression = query.scalar_projection(index).ok_or_else(sql_error::unsupported)?;
                let presence = |relation: query::RelationIndex| {
                    let alias = query.relations.get(relation.0)?.visible_name();
                    images.contains(&alias).then_some(target_width.saturating_sub(2) + usize::from(alias == b"new"))
                };
                let whole = match &expression {
                    query::Expr::Call { function: query::Function::WholeRow(r, _), .. } => presence(*r),
                    _ => None,
                };
                let mut invalid = false;
                expression.substitute_columns(&mut |var, level| {
                    let source = query.relations.get(var.relation.0)?;
                    if level != 0 || (var.relation.0 != 0 && !images.contains(&source.visible_name())) {
                        return None;
                    }
                    let flag = presence(var.relation);
                    let result = returned_field(source, var, stop, target.rule_image.as_deref());
                    invalid |= result.is_none();
                    match flag {
                        Some(slot) if whole.is_none() => Some(guard_image(result?, slot)),
                        _ => result,
                    }
                });
                if invalid { return Err(sql_error::unsupported()); }
                expression.substitute_columns(&mut |mut var, level| {
                    if level != 0 { return None; }
                    if var.relation.0 == 0 {
                        needs_xmin |= var.catalog_id().is_some_and(|id| id.0 == catalog::XMIN_COLUMN);
                        return None;
                    }
                    if let Some(source) = query.relations.get(var.relation.0) {
                        let alias = source.visible_name();
                        if images.contains(&alias) {
                            let id = var.catalog_id()?.0;
                            let offset = slots[..image_width].iter().position(|slot| *slot == id)?;
                            let base = if alias == b"old" { image_start } else { image_start + image_width };
                            var.relation = query::RelationIndex(0);
                            var.identity = query::ColumnIdentity::Output(query::OutputOrdinal(base + offset));
                            return Some(query::Expr::Column(query::ColumnRef::Column(var)));
                        }
                    }
                    if missing_source { return Some(query::Expr::Null); }
                    // NOT MATCHED INSERT reads the source as the left
                    // side of its anti join, while RETURNING names it second.
                    if matches!(kind, crate::WriteKind::Insert) { var.relation.0 -= 1; }
                    // Keep just the referenced source values from the exact
                    // join row chosen for this mutation. Target variables
                    // still read the final image after BEFORE triggers.
                    let pos = captured.iter().position(|v| v == &var).unwrap_or_else(|| {
                        let index = captured.len();
                        captured.push(var.clone());
                        inputs.push(query::TargetEntry {
                            sql_type: Some(var.column_type.sql_type.clone()),
                            expression: query::Expr::Column(query::ColumnRef::Column(var.clone())),
                            source_name: Default::default(), original_name: None,
                            display_name: Default::default(), from_star: false,
                            explicit_alias: false, parameter_template: None,
                        });
                        slots.push(0); // Addressed by ordinal, never by catalog ID.
                        index
                    });
                    var.relation = query::RelationIndex(0);
                    var.identity = query::ColumnIdentity::Output(query::OutputOrdinal(target_width + pos));
                    Some(query::Expr::Column(query::ColumnRef::Column(var)))
                });
                if let Some(slot) = whole {
                    expression = guard_image(expression, slot);
                }
                if explain { output.push(expression.clone()); }
                expressions.push(codegen::row_expression(&expression, &slots)?);
            }
            Ok(())
        })?;
        let columns = read.columns().to_vec();
        let projection = if needs_query {
            read.returning_input()?;
            ReturningProjection::Query(Box::new(read))
        } else {
            ReturningProjection::Row(expressions)
        };
        Ok(Self { output, columns, projection, needs_xmin, images: !images.is_empty(), source_width: captured.len() })
    }
}

impl ModifyTarget<crate::rows::BindingId> {
    fn destination<'a>(&'a self, relation: Option<&'a catalog::Relation>) -> error::Result<Target<'a>> {
        match self {
            ModifyTarget::Table(_) => Ok(Target::Table(relation.ok_or_else(sql_error::invalid_row)?)),
            ModifyTarget::View(view) => Ok(Target::View(view)),
        }
    }

}

impl WritePlan {
    fn events(&self, target: Target<'_>) -> StatementEvents {
        let mut events = StatementEvents::default();
        if !target.triggers().is_empty() {
            for plan in std::iter::once(self).chain(&self.actions) {
                events.include(target, &plan.target.operation);
                if let Some(conflict) = &plan.conflict {
                    if let Some(update) = conflict.update.as_ref().filter(|_| conflict.select_lock.is_none()) {
                        events.include(target, &update.operation);
                    }
                }
            }
        }
        events
    }

    pub(super) fn columns(&self) -> &[crate::SelectColumn] {
        self.returning.as_ref().map_or(&[], |output| &output.columns)
    }

    pub(super) fn output(&self) -> &[query::Expr] {
        self.returning.as_ref().map_or(&[], |r| &r.output)
    }

    pub(super) fn conflict_terms(&self) -> Option<(&[engine::TabletId], bool, &[query::Predicate])> {
        self.conflict.as_ref().map(|c| (c.arbiters.as_slice(), c.select_lock.is_some(), c.conditions.as_slice()))
    }

    pub(super) fn compile(
        access: &Access<'_>,
        write: crate::WriteSource<'_>,
        types: binding::state::Parameters<'_>,
    ) -> error::Result<Self> {
        if let Some((first, rest)) = write.node.merge_actions() {
            // Bind and authorize every branch before any branch runs.
            let compile = |node| Self::compile(access, crate::WriteSource { node, ..write }, types);
            let mut plan = compile(first)?;
            plan.actions = rest.iter().map(compile).collect::<error::Result<_>>()?;
            if let Some(join) = &mut plan.join {
                for action in &plan.actions {
                    if let Some(other) = &action.join { join.include(other); }
                }
            }
            return Ok(plan);
        }
        if let Some((mutation, projection)) = write.node.returning_projection() {
            let mutation = crate::WriteSource { node: &mutation, ..write };
            let query = crate::QuerySource { node: &projection, source: write.source, settings: write.settings };
            if let Some(target) = mutation.node.joined_write_target() {
                return Self::joined(access, mutation, types, target, Some(query));
            }
            if mutation.node.insert_select().is_some() && mutation.node.is_merge_action() {
                return Self::insert_query(access, mutation, types, Some(query));
            }
            let mut plan = Self::compile(access, mutation, types)?;
            plan.returning = Some(Returning::bind(access, query, types, &plan.target, &mut Vec::new(), false)?);
            return Ok(plan);
        }
        if let Some((keys, insert)) = write.node.conflict_target() {
            let mut plan = Self::compile(access, crate::WriteSource { node: &insert, ..write }, types)?;
            let table = access.resolve(plan.target.table.stored()?)?;
            plan.conflict = Some(Conflict::compile(access, write, &table, keys, &plan, types)?);
            return Ok(plan);
        }
        if let Some(target) = write.node.joined_write_target() {
            return Self::joined(access, write, types, target, None);
        }
        if write.node.insert_select().is_none() {
            let target = binding::write_target(write.node).ok_or_else(sql_error::unsupported)?;
            let mut family = Vec::new();
            let table = access.write_target((&target.source).into(), &target.kind, Some(&mut family))?;
            if target.source.only && table.views.is_empty() { family.clear(); }
            let root = crate::prepare_write(access.resolver()?, write, types, |_, _| Ok(table))?;
            // Bind against each physical layout before writing anything. Child
            // columns need not share the parent's IDs, order, or primary key.
            let children = Self::compile_children(access, &root, family, write, types, false)?;
            return Ok(Self { join: None, target: root, conflict: None, returning: None, actions: Vec::new(), key_width: 0, source: None, children });
        }
        Self::insert_query(access, write, types, None)
    }

    fn compile_children(
        access: &Access<'_>, root: &crate::CompiledWrite<crate::rows::BindingId>,
        family: Vec<catalog::Relation>, write: crate::WriteSource<'_>,
        types: binding::state::Parameters<'_>, locator: bool,
    ) -> error::Result<Vec<crate::CompiledWrite<crate::rows::BindingId>>> {
        if family.is_empty() { return Ok(Vec::new()); }
        let parent = access.resolve(root.table.stored()?)?;
        family.into_iter().map(|member| {
            let name = crate::TableReference {
                schema: Some(member.schema_name.as_bytes()), name: member.name.as_bytes(),
            };
            let mut table = access.inherited_write(name)?;
            if table.handle.stored()?.version != member.version() {
                return Err(engine::TransactionError::Outcome(TxFailure::StaleSchema).into());
            }
            table.catalog.schema = parent.schema_name.as_bytes().to_vec();
            if locator {
                table.catalog.columns.push(crate::rows::heap_locator(&member).ok_or_else(sql_error::unsupported)?);
            }
            table.views = root.views.clone();
            if let Some(first) = table.views.first_mut() {
                first.retarget(&member)?;
                table.via_view = true;
            }
            crate::prepare_write(access.resolver()?, write, types, |_, _| Ok(table))
        }).collect()
    }

    fn insert_query(
        access: &Access<'_>, write: crate::WriteSource<'_>, types: binding::state::Parameters<'_>,
        returning: Option<crate::QuerySource<'_>>,
    ) -> error::Result<Self> {
        let query = write.node.insert_select().ok_or_else(sql_error::unsupported)?;
        let input = crate::QuerySource { node: query, source: write.source, settings: write.settings };
        Self::projected(access, input, types, 0, None, returning, false, |inputs| {
            let node = write.node.insert_parameter_row(inputs.len()).ok_or_else(sql_error::unsupported)?;
            let row = crate::WriteSource { node: &node, ..write };
            let params = binding::state::Parameters::Prepared(inputs);
            if write.node.is_merge_action() {
                crate::prepare_write(access.resolver()?, row, params, |table, kind|
                    access.action_target(table, kind, crate::write::ViewCommand::Merge))
            } else {
                compile_write(access, row, params)
            }
        })
    }

    fn joined(
        access: &Access<'_>,
        write: crate::WriteSource<'_>,
        types: binding::state::Parameters<'_>,
        target: parser::query::NamedTable<'_>,
        returning: Option<crate::QuerySource<'_>>,
    ) -> error::Result<Self> {
        let kind = match write.node.kind() {
            parser::NodeKind::Delete => crate::WriteKind::Delete,
            parser::NodeKind::Update => crate::WriteKind::Update,
            _ => return Err(sql_error::unsupported()),
        };
        let command = if write.node.is_merge_action() { crate::write::ViewCommand::Merge }
            else { crate::write::ViewCommand::Joined };
        let mut family = Vec::new();
        let mut table = access.joined_target((&target).into(), &kind, command, &mut family)?;
        if target.only && table.views.is_empty() { family.clear(); }
        let relation;
        let (key, nulls_not_distinct, locator) = match &table.handle {
            ModifyTarget::View(_) => (vec![], false, None),
            ModifyTarget::Table(id) => {
                relation = access.resolve(id)?;
                if let Some(column) = crate::rows::heap_locator(&relation) {
                    table.catalog.columns.push(column.clone());
                    let mut field = column.clone();
                    for layer in &mut table.views { field = layer.add_locator(field); }
                    (vec![crate::rows::HEAP_LOCATOR], false, Some(column))
                } else {
                    let (key, nulls) = write_key(&relation)?;
                    (key, nulls, None)
                }
            }
        };
        let (select, mutation) = write.node.joined_write_plans(&key, nulls_not_distinct, locator.is_some()).ok_or_else(sql_error::unsupported)?;
        let input = crate::QuerySource { node: &select, source: write.source, settings: write.settings };
        let inherited = !family.is_empty();
        if inherited && locator.is_none() { return Err(sql_error::unsupported()); }
        let mut children = Vec::new();
        let mut plan = Self::projected(access, input, types, key.len(), locator.map(|c| (c, inherited)), returning, write.node.missing_merge_source(), |inputs| {
            let source = crate::WriteSource { node: &mutation, ..write };
            let types = binding::state::Parameters::Prepared(inputs);
            let root = crate::prepare_write(access.resolver()?, source, types, |_, _| Ok(table))?;
            children = Self::compile_children(access, &root, family, source, types, true)?;
            Ok(root)
        })?;
        plan.children = children;
        Ok(plan)
    }

    // Assignment columns determine the types of unknown parameters, strings
    // and NULLs before a standalone SELECT would default them to text.
    fn projected(
        access: &Access<'_>,
        input: crate::QuerySource<'_>,
        types: binding::state::Parameters<'_>,
        key_width: usize,
        locator: Option<(catalog_types::Column, bool)>,
        returning: Option<crate::QuerySource<'_>>,
        missing_source: bool,
        target: impl FnOnce(&[Option<sql_types::SqlType>]) -> error::Result<crate::CompiledWrite<crate::rows::BindingId>>,
    ) -> error::Result<Self> {
        let resolver = access.resolver()?;
        let mut analyzed = crate::select::analyze_select(resolver, b"", input,
            crate::select::SelectPurpose::WriteSource(types), || Ok(access))?;
        if let Some((column, _)) = &locator {
            analyzed.query.projection[0].sql_type = Some(column.column_type.sql_type.clone());
        }
        analyzed.write_input = locator.map(|(column, inherited)| WriteInput::Heap { column, inherited });
        let output = &mut analyzed.query.projection;
        let projected = output.iter().map(|column| match &column.expression {
            query::Expr::Null => None,
            query::Expr::Literal(lit) if lit.form == query::LiteralForm::Text => None,
            query::Expr::Parameter(query::BoundParameter::Prepare { sql_type, .. }) => sql_type.clone(),
            _ => column.sql_type.clone(),
        }).collect::<Vec<_>>();
        let target = target(&projected)?;
        if let ModifyTarget::View(view) = &target.table {
            if !matches!(target.kind, crate::WriteKind::Insert) {
                analyzed.write_input = Some(WriteInput::View(view.metadata.clone()));
            }
        }
        let lookup = binding::state::Binder::new(resolver, types);
        for ((column, known), assigned) in output.iter_mut().zip(&projected).zip(target.parameter_types(projected.len())) {
            if known.is_none() {
                let ty = assigned.ok_or_else(sql_error::unsupported)?;
                column.expression = binding::assignment_expression(&lookup, column.expression.clone(), ty.clone())?;
                column.sql_type = Some(ty);
            }
        }
        let returning = if let Some(query) = returning {
            Some(Returning::bind(access, query, types, &target, output, missing_source)?)
        } else {
            None
        };
        let join = if input.settings.explain_write {
            super::explain::mutation::Join::capture(access, resolver, &analyzed.query, &target, missing_source)
        } else { None };
        let source = analyzed.plan(resolver)?;
        Ok(Self {join, target, conflict: None, returning, actions: Vec::new(), key_width, source: Some(source), children: Vec::new()})
    }

    pub(super) fn parameter_types(&self, count: usize) -> Vec<Option<sql_types::SqlType>> {
        let mut types = match &self.source {
            Some(source) => source.parameter_types(count),
            None => self.target.parameter_types(count),
        };
        if let Some(Returning { projection: ReturningProjection::Query(read), .. }) = &self.returning {
            for (slot, inferred) in types.iter_mut().zip(read.parameter_types(count)) {
                if slot.is_none() { *slot = inferred; }
            }
        }
        if let Some(conflict) = &self.conflict {
            for (slot, inferred) in types.iter_mut().zip(&conflict.parameters) {
                if slot.is_none() { slot.clone_from(inferred); }
            }
        }
        for action in &self.actions {
            for (slot, inferred) in types.iter_mut().zip(action.parameter_types(count)) {
                if slot.is_none() { *slot = inferred; }
            }
        }
        types
    }

    fn route_inherited_rows(
        &self, access: &Access<'_>, parameters: &[ScalarValue], eval: scalar::EvalContext<'_>,
        control: ExecContext<'_>, mut merge: Option<&mut MergeRows>,
    ) -> error::Result<std::collections::BTreeMap<catalog::Oid, Vec<Vec<ScalarValue>>>> {
        let source = self.source.as_ref().ok_or_else(sql_error::invalid_row)?;
        let mut routed = std::collections::BTreeMap::<catalog::Oid, Vec<Vec<ScalarValue>>>::new();
        let merging = merge.is_some();
        let mut local = std::collections::HashSet::new();
        let seen = merge.as_mut().map_or(&mut local, |state| &mut state.seen);
        // Drain the join against its statement snapshot before
        // modifying any family member, including self joins.
        source.execute(parameters, access, control, eval, |mut batches| {
            while let Some(batch) = batches.next_batch(std::num::NonZeroUsize::new(64).unwrap())? {
                for row in batch {
                    let (oid, fields) = row.split_last().ok_or_else(sql_error::invalid_row)?;
                    let oid = catalog::Oid(oid.as_i64().map_err(scalar::Error::from)?
                        .ok_or_else(sql_error::invalid_row)? as u32);
                    let mut key = row_store::not_distinct_key(&fields[..self.key_width])?;
                    key.extend_from_slice(&oid.0.to_be_bytes());
                    if seen.insert(key) {
                        routed.entry(oid).or_default().push(fields.to_vec());
                    } else if merging { return Err(duplicate_merge_target()); }
                }
            }
            Ok(())
        })?;
        Ok(routed)
    }

    fn execute(
        &self,
        access: &Access<'_>,
        writer: &mut Writer<'_>,
        target: Target<'_>,
        input: MutationInput<'_>,
        eval: scalar::EvalContext<'_>,
        control: ExecContext<'_>,
        merge: Option<&mut MergeRows>,
    ) -> error::Result<u64> {
        let mut affected = std::collections::HashSet::new();
        let external = input.parameters;
        self.for_inputs(access, target, input, eval, control, merge, |parameters| {
            let table = match target {
                Target::View(view) => {
                    let input_batch = input.batch;
                    let (input, old) = if self.source.is_some() && !matches!(self.target.kind, crate::WriteKind::Insert) {
                        let width = view.metadata.columns.len();
                        let split = parameters.len().checked_sub(width).ok_or_else(sql_error::invalid_row)?;
                        let (params, image) = parameters.split_at(split);
                        (params, Some(image))
                    } else {
                        (parameters, None)
                    };
                    let width = self.returning.as_ref().map_or(0, |output| output.source_width);
                    let split = input.len().checked_sub(width).ok_or_else(sql_error::invalid_row)?;
                    let (mutation, captured) = input.split_at(split);
                    let mut rows = view::ViewRows {
                        writer, access, checks: &self.target.checks, eval, control, old, captured,
                    };
                    return executor::execute_write_batch(&self.target.operation, mutation, &mut rows, view, eval, control, input_batch, |_, _| Ok(true));
                }
                Target::Table(table) => table,
            };
            if let Some(conflict) = &self.conflict {
                let executor::plan::write::WriteOperation::Insert { rows, .. } = &self.target.operation else {
                    return Err(sql_error::unsupported());
                };
                return executor::execute_insert(rows, parameters, &mut writer.statement(&self.target.checks, eval), table, eval, control,
                    |writer, row| conflict.apply(writer, table, row, external, eval, control, &mut affected));
            }
            let width = self.returning.as_ref().map_or(0, |output| output.source_width);
            if width == 0 {
                let result = self.target.execute_batch(writer, table, parameters, eval, control, input.batch)?;
                for (target, operation) in &self.target.also {
                    let mut nested = writer.nested();
                    let _active = writer.session.use_relation(target.oid());
                    nested.prepare_references(access.instance.catalog()?, target)?;
                    let mut events = StatementEvents::default();
                    events.include(Target::Table(target), operation);
                    events.bind(&mut nested, target)?;
                    let mut after = AfterQueue::default();
                    after.begin(&nested, Target::Table(target), &events, &mut writer.trigger_checks)?;
                    executor::execute_write(operation, parameters, &mut nested.direct(), target, eval, control)?;
                    after.submit(&mut nested, Target::Table(target), &events, &mut writer.trigger_checks)?;
                    after.finish(access, &nested, &mut writer.trigger_checks)?;
                }
                return Ok(result);
            }
            self.target.execute_joined(writer, table, parameters, width, eval, control)
        })
    }

    /// A rule action uses the original query inputs, including joins.
    /// Keep source iteration and duplicate-target handling in one place.
    fn for_inputs(
        &self,
        access: &Access<'_>,
        target: Target<'_>,
        input: MutationInput<'_>,
        eval: scalar::EvalContext<'_>,
        control: ExecContext<'_>,
        mut merge: Option<&mut MergeRows>,
        mut apply: impl FnMut(&[ScalarValue]) -> error::Result<(u64, u64)>,
    ) -> error::Result<u64> {
        let parameters = input.parameters;
        if matches!(input.batch, WriteBatch::Empty) { return Ok(0); }
        if let Some(row) = input.source {
            return apply(row).map(|counts| self.target.affected(counts));
        }
        let Some(source) = &self.source else {
            return apply(parameters).map(|counts| self.target.affected(counts));
        };
        // A join can emit the same target more than once. Finish the scan
        // before changing its inputs, including for self joins.
        let mut local = std::collections::HashSet::new();
        let merging = merge.is_some();
        let seen = merge.as_mut().map_or(&mut local, |state| &mut state.seen);
        let mut pending = Vec::new();
        let mut changed = 0;
        source.execute(parameters, access, control, eval, |mut batches| {
            while let Some(batch) = batches.next_batch(std::num::NonZeroUsize::new(64).unwrap())? {
                for row in batch {
                    if self.key_width > 0 {
                        let key = row_store::not_distinct_key(&row[..self.key_width])?;
                        if seen.insert(key) {
                            pending.push(row);
                        } else if merging {
                            return Err(duplicate_merge_target());
                        }
                        continue;
                    }
                    if matches!(target, Target::View(_)) && !matches!(self.target.kind, crate::WriteKind::Insert) {
                        // Two matches with equal view attributes represent two
                        // calls. There is no physical row identity to deduplicate.
                        pending.push(row);
                        continue;
                    }
                    changed += self.target.affected(apply(&row)?);
                }
            }
            Ok(())
        })?;
        let first = merge.as_ref().map_or(0, |state| state.locators.len());
        for row in pending {
            let (matched, written) = apply(&row)?;
            if written != 0 && self.returning.is_some() && matches!(target, Target::Table(table) if crate::rows::heap_locator(table).is_some()) {
                if let Some(state) = &mut merge {
                    let locator = row[0].as_i64().map_err(scalar::Error::from)?.ok_or_else(sql_error::invalid_row)?;
                    state.locators.push(row_store::key(locator));
                }
            }
            changed += if matches!(self.target.kind, crate::WriteKind::Delete) { written } else { matched };
        }
        if let (Some(state), Target::Table(table)) = (merge, target) {
            if state.locators.len() > first && !table.indexes().is_empty() {
                access.instance.engine().heap_scan_positions(table.leaf()?.base.tablet, &mut state.locators[first..]);
            }
        }
        Ok(changed)
    }
}

fn duplicate_merge_target() -> error::Error {
    let mut report = sql_error::Diagnostic::error(sql_error::SqlState::CARDINALITY_VIOLATION,
        "MERGE command cannot affect row a second time");
    report.hint = Some("Ensure that not more than one source row matches any one target row.".into());
    report.into()
}

fn write_key(table: &catalog::Relation) -> error::Result<(Vec<&str>, bool)> {
    if table.has_descendants() || table.is_partitioned() {
        return Err(sql_error::unsupported());
    }
    let leaf = table.leaf()?;
    // Nullable components identify one row only when the index enforces
    // NULLS NOT DISTINCT and the write uses the same equality semantics.
    let keys = std::iter::once((vec![leaf.codec.primary_slot()], false)).chain(leaf.indexes.iter()
        .filter(|index| index.unique && index.predicate.is_none())
        .filter_map(|index| Some((table.unique_key(index.tablet)?.1?, index.nulls_not_distinct))));
    for (key, nulls_not_distinct) in keys {
        let columns = key.iter().map(|&slot| &leaf.codec.columns()[slot]);
        if !key.is_empty() && columns.clone().all(|c| {
            c.visibility == catalog_types::ColumnVisibility::Visible && (nulls_not_distinct || c.not_null_for_read)
        }) {
            let names = columns.map(|c| std::str::from_utf8(&c.name).map_err(|_| sql_error::invalid_row()))
                .collect::<error::Result<_>>()?;
            return Ok((names, nulls_not_distinct));
        }
    }
    Err(sql_error::unsupported())
}

#[derive(Clone, Copy)]
enum WriteTimeout {
    Transaction,
    Statement,
    Lock,
}

impl WriteTimeout {
    fn error(self) -> error::Error {
        match self {
            Self::Transaction => TxFailure::TimedOut.into(),
            Self::Statement => executor::ReadInterruption::TimedOut.into(),
            Self::Lock => TxFailure::Conflict.into(),
        }
    }
}

struct WriteDeadlines {
    transaction: Option<Instant>,
    statement: Option<Instant>,
    lock: Option<Instant>,
}

impl WriteDeadlines {
    fn earliest(&self) -> Option<(Instant, WriteTimeout)> {
        [
            (self.transaction, WriteTimeout::Transaction),
            (self.statement, WriteTimeout::Statement),
            (self.lock, WriteTimeout::Lock),
        ]
        .into_iter()
        .filter_map(|(deadline, reason)| deadline.map(|deadline| (deadline, reason)))
        .min_by_key(|(deadline, _)| *deadline)
    }
}

impl Session {
    pub(super) fn write(
        &mut self,
        write: crate::WriteSource<'_>,
        prepared: Option<(&super::PreparedMetadata, &[ScalarValue])>,
        emit: &mut impl FnMut(&[crate::SelectColumn], Vec<Vec<ScalarValue>>, super::ObjectNames<'_>) -> error::Result<()>,
    ) -> error::Result<Reply> {
        let implicit = self.autocommit() && self.active.is_none();
        let (result, labels) = self.with_statement(implicit, |session, access, writer, control, pending| {
            let result = session.execute_write(access, writer, control, pending, write, super::execution_parameters(prepared))?;
            if let Some((metadata, _)) = prepared {
                metadata.validate_result(result.returned.as_ref().map_or(&[], |(columns, _)| columns))?;
            }
            let labels = returning_labels(access, result.returned.as_ref())?;
            Ok((result, labels))
        })?;
        self.publish_settings(result.settings);
        if let Some((columns, rows)) = result.returned {
            emit(&columns, rows, super::ObjectNames(Some(super::Labels::Saved(&labels))))?;
        }
        Ok(result.reply)
    }

    fn write_deadlines(&self, tx: &engine::Transaction, started: Instant) -> WriteDeadlines {
        WriteDeadlines {
            transaction: tx.deadline(),
            statement: self.timeout(Key::QueryTimeout).and_then(|t| started.checked_add(t)),
            lock: None,
        }
    }

    pub(crate) fn nested_control(
        &self, tx: &engine::Transaction, started: Instant,
    ) -> error::Result<ExecContext<'static>> {
        self.write_control(&self.write_deadlines(tx, started))
    }

    fn write_control(&self, deadlines: &WriteDeadlines) -> error::Result<ExecContext<'static>> {
        Ok(match self.check_write(deadlines)? {
            Some((deadline, WriteTimeout::Transaction)) => ExecContext::transaction_deadline(deadline, None),
            Some((deadline, _)) => ExecContext::new(deadline, None),
            None => ExecContext::default(),
        }.with_sort_target(self.sort_target()))
    }

    pub(super) fn nested_write(
        &self,
        access: &Access<'_>,
        writer: &mut Writer<'_>,
        control: ExecContext<'_>,
        pending: &mut crate::rows::DeferredChecks,
        write: crate::WriteSource<'_>,
        params: (binding::state::Parameters<'_>, &[ScalarValue]),
    ) -> error::Result<(u64, Option<super::QueryRows>)> {
        let result = self.execute_write(access, writer, control, pending, write, params)?;
        let WriteResult { reply: Reply::Command(_, Some(changed)), settings: None, returned } = result else {
            return Err(sql_error::unsupported());
        };
        Ok((changed, returned))
    }

    pub(super) fn statement_writer<'a>(
        &'a self,
        access: &'a Access<'_>,
        notice: &'a dyn Fn(String),
    ) -> error::Result<Writer<'a>> {
        let tx = access.owner.ok_or_else(sql_error::invalid_row)?;
        let statement = access.statement.ok_or_else(sql_error::invalid_row)?;
        let engine = self.instance.engine();
        Ok(Writer {
            nested_command: self.nested_command.get(),
            details: Default::default(),
            session: self,
            trigger_checks: Default::default(),
            date_style: sql_types::postgres::DateStyle::parse(self.date_style()),
            sequences: &self.sequences,
            notice,
            references: Default::default(),
            update_rule: None,
            suppress: Vec::new(),
            row_actions: Vec::new(),
            after_rows: Vec::new(),
            merge: false,
            returned: None,
            return_old_xmin: false,
            return_images: false,
            transitions: Default::default(),
            statement,
            rows: row_store::RowWriter::new(engine.statement_writes(tx, statement)),
            engine,
            tx,
            snapshot: &access.snapshot,
            resolver: access.resolver()?,
            authorized_functions: Default::default(),
        })
    }

    fn execute_write(
        &self,
        access: &Access<'_>,
        writer: &mut Writer<'_>,
        control: ExecContext<'_>,
        pending: &mut crate::rows::DeferredChecks,
        write: crate::WriteSource<'_>,
        params: (binding::state::Parameters<'_>, &[ScalarValue]),
    ) -> error::Result<WriteResult> {
        let mut after = AfterQueue::default();
        let result = self.execute_mutation(access, writer, control, pending, &mut after, write, params, RuleScope::Statement)?;
        after.finish(access, writer, pending)?;
        Ok(result)
    }

    fn run_merge_read(
        &self, access: &Access<'_>, control: ExecContext<'_>,
        plan: &super::ReadPlan, parameters: &[ScalarValue],
    ) -> error::Result<WriteResult> {
        let functions = super::functions::Calls::new(self, access);
        functions.evaluate(|eval| {
            plan.execute(parameters, access, control, eval, |mut batches| {
                while batches.next_batch(std::num::NonZeroUsize::new(64).unwrap())?.is_some() {}
                Ok(())
            })
        })?;
        Ok(WriteResult { reply: Reply::Command("MERGE", Some(0)), returned: None, settings: functions.changes() })
    }

    fn execute_mutation(
        &self, access: &Access<'_>, writer: &mut Writer<'_>, control: ExecContext<'_>,
        pending: &mut crate::rows::DeferredChecks, after: &mut AfterQueue,
        write: crate::WriteSource<'_>,
        (types, parameters): (binding::state::Parameters<'_>, &[ScalarValue]),
        scope: RuleScope,
    ) -> error::Result<WriteResult> {
        if let Some(node) = write.node.merge_read() {
            let query = crate::QuerySource { node, source: write.source, settings: write.settings };
            let plan = super::compile_read(access, query, types)?;
            return self.run_merge_read(access, control, &plan, parameters);
        }
        if write.node.requires_cte_materialization() {
            let params = (types, parameters);
            if commands::has_commands(write.into()) {
                let result = self.run_commands(access, writer, control, pending, after, write.into(), params)?;
                let commands::Output::Write(result) = result else { return Err(sql_error::invalid_row()) };
                return Ok(result);
            }
            let common = self.execute_definitions(access, writer, control, pending, after, write.into(), params)?;
            let body = write.node.without_with_clause();
            return self.execute_mutation(&access.with_common(&common), writer, control, pending, after,
                crate::WriteSource { node: &body, ..write }, params, scope.with_clause());
        }
        let mut plan = self.bind_mutation(access, writer, write, types, scope)?;
        let parameters = crate::relation_names::bind(access, types, parameters)?;
        self.run_mutation(access, writer, control, pending, after, &mut plan,
            MutationInput { parameters: &parameters, ..Default::default() }, write.node.merge_actions().is_some())
    }

    fn bind_mutation(
        &self, access: &Access<'_>, writer: &Writer<'_>, write: crate::WriteSource<'_>, types: binding::state::Parameters<'_>,
        scope: RuleScope,
    ) -> error::Result<WritePlan> {
        let plan = WritePlan::compile(access, write, types);
        // Binding can wait on a DDL lock. Recheck the snapshot before running any functions.
        if ((self.autocommit() && self.active.is_none()) || writer.tx.isolation() == Isolation::ReadCommitted)
            && access.needs_rebind(&plan)?
        {
            return Err(TxFailure::StaleWrite.into());
        }
        let plan = plan?;
        let scope = if write.node.has_command_with() { scope.with_clause() } else { scope };
        plan.check_rule_scope(access, scope)?;
        if writer.tx.is_read_only() { return Err(TxFailure::ReadOnly.into()); }
        Ok(plan)
    }

    fn run_mutation(
        &self, access: &Access<'_>, writer: &mut Writer<'_>, control: ExecContext<'_>,
        pending: &mut crate::rows::DeferredChecks, after: &mut AfterQueue, plan: &mut WritePlan,
        input: MutationInput<'_>, merging: bool,
    ) -> error::Result<WriteResult> {
        let relation = match &plan.target.table {
            ModifyTarget::Table(id) => Some(access.resolve(id)?),
            ModifyTarget::View(_) => None,
        };
        let target = plan.target.table.destination(relation.as_ref())?;
        let _active = self.use_relation(target.oid());
        writer.transitions = Default::default();
        let events = plan.events(target);
        after.begin(writer, target, &events, pending)?;
        let actions = std::mem::take(&mut plan.actions);
        let mut merge = merging.then(MergeRows::default);
        writer.merge = merge.is_some();
        let mut run = |plan: &mut WritePlan| self.execute_action(access, writer, control, pending, after, plan, relation.as_ref(), input, merge.as_mut());
        let mut result = run(plan)?;
        let mut changed = 0;
        for mut action in actions {
            let extra = run(&mut action)?;
            let Reply::Command(_, Some(count)) = extra.reply else { return Err(sql_error::unsupported()) };
            changed += count;
            if let Some((_, rows)) = extra.returned {
                result.returned.as_mut().ok_or_else(sql_error::invalid_row)?.1.extend(rows);
            }
            result.settings = extra.settings.or(result.settings);
        }
        after.submit(writer, plan.target.table.destination(relation.as_ref())?, &events, pending)?;
        if let Some(merge) = merge {
            let Reply::Command(_, Some(count)) = result.reply else { return Err(sql_error::unsupported()) };
            result.reply = Reply::Command("MERGE", Some(count + changed));
            merge.restore_scan_order(&mut result.returned)?;
        }
        Ok(result)
    }

    fn execute_action(
        &self, access: &Access<'_>, writer: &mut Writer<'_>, control: ExecContext<'_>,
        pending: &mut crate::rows::DeferredChecks, after: &mut AfterQueue, plan: &mut WritePlan, relation: Option<&catalog::Relation>, input: MutationInput<'_>,
        mut merge: Option<&mut MergeRows>,
    ) -> error::Result<WriteResult> {
        let parameters = input.parameters;
        let checks = std::cell::RefCell::new(crate::rows::DeferredChecks::default());
        let functions = super::functions::Calls::new(self, access).with_checks(&checks);
        writer.returned = plan.returning.as_ref().map(|_| Vec::new());
        writer.return_images = plan.returning.as_ref().is_some_and(|output| output.images || plan.target.rule_image.is_some());
        writer.return_old_xmin = plan.returning.as_ref().is_some_and(|output| output.needs_xmin);
        let destination = plan.target.table.destination(relation)?;
        let width = destination.columns().len();
        writer.details = plan.target.details.clone();
        let (event, tag) = match plan.target.kind {
            crate::WriteKind::Insert => (catalog::TriggerEvent::Insert, "INSERT"),
            crate::WriteKind::Delete => (catalog::TriggerEvent::Delete, "DELETE"),
            crate::WriteKind::Update => (catalog::TriggerEvent::Update, "UPDATE"),
        };
        let mut changed = 0;
        if let Target::Table(table) = destination {
            let catalog = self.instance.catalog()?;
            let mut routed = std::collections::BTreeMap::<catalog::Oid, Vec<Vec<ScalarValue>>>::new();
            let inherited_join = !plan.children.is_empty() && plan.source.is_some();
            for (index, target) in std::iter::once(&plan.target).chain(&plan.children).enumerate() {
                let child;
                let relation = if index == 0 {
                    table
                } else {
                    child = access.resolve(target.table.stored()?)?;
                    &child
                };
                let _active_child = (index != 0).then(|| self.use_relation(relation.oid()));
                let first = writer.returned.as_ref().map_or(0, Vec::len);
                writer.row_actions.clear();
                writer.transitions.bind(table, relation, event)?;
                if plan.conflict.as_ref().is_some_and(|c| c.update.is_some() && c.select_lock.is_none()) {
                    writer.transitions.bind(table, relation, catalog::TriggerEvent::Update)?;
                }
                writer.prepare_references(catalog, relation)?;
                self.prepare_row_actions(access, writer, relation, event, Some(target.table.stored()?))?;
                changed += functions.evaluate(|eval| {
                    let result = if inherited_join {
                        if index == 0 {
                            routed = plan.route_inherited_rows(access, parameters, eval, control, merge.as_deref_mut())?;
                        }
                        let mut count = 0;
                        let captured = plan.returning.as_ref().map_or(0, |output| output.source_width);
                        for row in routed.remove(&relation.oid()).unwrap_or_default() {
                            count += target.affected(target.execute_joined(writer, relation, &row, captured, eval, control)?);
                        }
                        Ok(count)
                    } else if index == 0 {
                        plan.execute(access, writer, destination, input, eval, control, merge.as_deref_mut())
                    } else {
                        target.execute(writer, relation, parameters, eval, control)
                            .map(|counts| target.affected(counts))
                    };
                    result.map_err(|error| crate::diagnostic::with_assignment_target(error, relation))
                })?;
                if index != 0 {
                    writer.project_inherited_images(table, relation, first)?;
                }
                after.collect(writer, pending);
            }
            if !routed.is_empty() { return Err(TxFailure::StaleSchema.into()); }
        } else {
            changed = functions.evaluate(|eval| plan.execute(access, writer, destination, input, eval, control, merge))?;
            pending.append(std::mem::take(&mut writer.trigger_checks));
        }
        let returned = if let Some(output) = plan.returning.as_mut() {
            let images = writer.returned.take().ok_or_else(sql_error::invalid_row)?;
            let project = |image: values::Row, action, old_xmin: Option<u32>, leaf: catalog::Oid, system: bool| -> error::Result<values::Row> {
                control.check()?;
                let insert = matches!(plan.target.kind, crate::WriteKind::Insert);
                let mut values = image.into_values();
                if plan.target.rule_image.is_some() {
                    // RETURNING OLD/NEW on a rule projects the original update
                    // over OLD. Keep captured join columns after the images.
                    for i in 0..width {
                        values[i] = values[width + i].clone();
                        values[2 * width + i] = values[i].clone();
                    }
                    if !output.images {
                        values.drain(width..3 * width);
                    }
                }
                let xmin = if output.needs_xmin {
                    let xid = match action {
                        catalog::TriggerEvent::Delete => old_xmin.ok_or_else(sql_error::invalid_row)?,
                        _ => writer.tx.exposed_id() as u32,
                    };
                    ScalarValue::bigint(i64::from(xid))
                } else {
                    ScalarValue::NULL
                };
                if system {
                    let slot = values.len();
                    let Target::Table(table) = destination else { return Err(sql_error::unsupported()) };
                    crate::rows::append_system_columns(table, &mut values)?;
                    values[slot] = ScalarValue::bigint(leaf.into());
                    values.push(xmin.clone());
                }
                if insert {
                    let xmax = match action {
                        catalog::TriggerEvent::Insert => 0,
                        catalog::TriggerEvent::Update => writer.tx.id() as u32,
                        _ => return Err(sql_error::invalid_row()),
                    };
                    let slot = if system { values.len() } else { width };
                    values.insert(slot, ScalarValue::bigint(i64::from(xmax)));
                }
                if !system {
                    // Joined writes append captured source columns after the target.
                    let slot = width + usize::from(insert);
                    values.insert(slot, xmin);
                    values.insert(slot + 1, ScalarValue::bigint(leaf.into()));
                    if output.images {
                        let flags = slot + 2 + width * 2;
                        let present = |yes| if yes { ScalarValue::integer(1) } else { ScalarValue::NULL };
                        values.insert(flags, present(!matches!(action, catalog::TriggerEvent::Insert)));
                        values.insert(flags + 1, present(!matches!(action, catalog::TriggerEvent::Delete)));
                    }
                }
                Ok(values::Row::from_values(values))
            };
            let rows = match &mut output.projection {
                ReturningProjection::Row(expressions) => functions.evaluate(|eval| {
                    images.into_iter().map(|image| {
                        let image = project(image.row, image.event, image.old_xmin, image.table, false)?;
                        expressions.iter().map(|expr| {
                            Ok(expr.evaluate_row_with_parameters(&image, parameters, eval)?)
                        }).collect::<error::Result<Vec<_>>>()
                    }).collect::<error::Result<Vec<_>>>()
                })?,
                ReturningProjection::Query(read) => {
                    let input = read.returning_input()?;
                    input.clear();
                    for image in images {
                        input.push(project(image.row, image.event, image.old_xmin, image.table, true)?.into_values());
                    }
                    let mut rows = Vec::new();
                    let mut retained = 0;
                    functions.evaluate(|eval| {
                        read.execute(parameters, access, control, eval, |mut batches| {
                            while let Some(batch) = batches.next_batch(std::num::NonZeroUsize::new(64).unwrap())? {
                                control.account_rows(&mut retained, &batch)?;
                                rows.extend(batch);
                            }
                            Ok(())
                        })
                    })?;
                    rows
                }
            };
            changed = rows.len() as u64;
            Some((output.columns.clone(), rows))
        } else { None };
        let settings = functions.changes();
        pending.append(checks.into_inner());
        Ok(WriteResult { reply: Reply::Command(tag, Some(changed)), settings, returned })
    }

    pub(super) fn with_statement<T>(
        &mut self,
        implicit: bool,
        mut operation: impl FnMut(&Session, &Access<'_>, &mut Writer<'_>, ExecContext<'_>, &mut crate::rows::DeferredChecks) -> error::Result<T>,
    ) -> error::Result<T> {
        use engine::{transaction_failure, RowConflict};
        use error::transaction::Failure::{Deadlock, StaleSchema, StaleWrite, TimedOut};
        let started = Instant::now();
        let txn = match self.active.take() {
            Some(txn) => txn,
            None => self.begin_transaction(!implicit)?,
        };
        let instance = self.instance.clone();
        let engine = instance.engine();
        let mut deadlines = self.write_deadlines(&txn, started);
        let lock_timeout = self.timeout(Key::TransactionLockTimeout);
        let mut finish_failed = false;
        let mut successful_settings = None;
        let result = (|| loop {
            let control = self.write_control(&deadlines)?;
            let statement = engine.begin_statement(&txn)?;
            let mut pending = crate::rows::DeferredChecks::default();
            let changes = std::cell::RefCell::default();
            let attempt = (|| {
                let mut access = self.access_for(Some(&txn), Some(&statement))?;
                access.statement_settings = Some(&changes);
                let notice = |message| self.function_notice(message);
                let mut writer = self.statement_writer(&access, &notice)?;
                operation(self, &access, &mut writer, control, &mut pending)
            })();
            if let Err(error) = engine.end_statement(&txn, &statement, attempt.is_err()) {
                finish_failed = true;
                return match attempt {
                    Err(ref error)
                        if matches!(transaction_failure(error), Some(Deadlock | TimedOut)) =>
                    {
                        attempt
                    }
                    _ if deadlines
                        .transaction
                        .is_some_and(|deadline| Instant::now() >= deadline) =>
                    {
                        Err(WriteTimeout::Transaction.error())
                    }
                    _ => Err(error.into()),
                };
            }
            drop(statement);
            if attempt.is_ok() {
                successful_settings = changes.into_inner();
                self.deferred.append(pending);
            }
            match attempt {
                Err(ref error) if error.is::<RowConflict>() => {
                    if let Some(RowConflict(Some(release))) = error.downcast_ref() {
                        if deadlines.lock.is_none() {
                            deadlines.lock =
                                lock_timeout.and_then(|limit| Instant::now().checked_add(limit));
                        }
                        // The watch owns no statement boundary. Wait with only the
                        // enclosing transaction and release it before the next attempt.
                        loop {
                            // The condition variable wakes on lock release. Only
                            // client disconnects and shutdown need periodic checks.
                            let check_client = Duration::from_millis(50);
                            let wait = self.check_write(&deadlines)?.map_or(
                                check_client,
                                |(deadline, _)| {
                                    deadline
                                        .saturating_duration_since(Instant::now())
                                        .min(check_client)
                                },
                            );
                            if release.wait(wait) {
                                break;
                            }
                        }
                    }
                }
                Err(ref error)
                    if transaction_failure(error) == Some(StaleWrite)
                        && (implicit || txn.isolation() == Isolation::ReadCommitted) => {}
                Err(ref error) if implicit && transaction_failure(error) == Some(StaleSchema) => {}
                Err(ref error)
                    if matches!(
                        error.downcast_ref::<executor::ReadInterruption>(),
                        Some(
                            executor::ReadInterruption::TimedOut
                                | executor::ReadInterruption::TransactionTimedOut
                        )
                    ) =>
                {
                    self.check_write(&deadlines)?;
                    return Err(executor::ReadInterruption::TimedOut.into());
                }
                result => return result,
            }
            if implicit {
                engine.refresh_retry_snapshot(&txn)?;
            }
        })();

        if implicit && result.is_ok() {
            let ready = self.deferred.validate(self, &instance, &txn, self.search_path());
            self.deferred = Default::default();
            if let Err(error) = ready.and_then(|drops| self.drop_temporary_tables(&txn, &drops)) {
                let _ = engine.abort(&txn);
                return Err(error);
            }
            let settings = successful_settings.as_deref().unwrap_or(&self.settings);
            if let Err(error) = self.commit_transaction(&txn, settings) {
                let _ = engine.abort(&txn);
                return Err(error.into());
            }
        } else if implicit
            || finish_failed
            || result.as_ref().is_err_and(|error| {
                error.is::<crate::OutputError>()
                    || matches!(
                        transaction_failure(error),
                        Some(
                            Deadlock
                                | StaleWrite
                                | StaleSchema
                                | TimedOut
                                | TxFailure::RollbackRequired
                        )
                    )
            })
        {
            if let Err(error) = engine.abort(&txn) {
                if !implicit {
                    self.active = Some(txn);
                }
                return Err(error.into());
            }
        } else {
            self.active = Some(txn);
        }
        self.publish_settings(successful_settings);
        result
    }

    pub(super) fn timeout(&self, key: Key) -> Option<Duration> {
        let pg_key = match key {
            Key::QueryTimeout => Some(Key::StatementTimeout),
            Key::TransactionLockTimeout => Some(Key::LockTimeout),
            _ => None,
        };
        // Preserve explicitly selected legacy limits. A fresh PG session has
        // no implicit statement or lock deadline when its settings show zero.
        if let Some(pg_key) = pg_key.filter(|pg| self.settings.configured(*pg) || !self.settings.configured(key)) {
            let Some(Setting::Integer(ms)) = self.settings.get(pg_key) else { unreachable!() };
            return (*ms != 0).then(|| Duration::from_millis(*ms));
        }
        let setting = self.settings.get(key)?;
        let micros = match setting {
            Setting::Integer(value) => *value,
            Setting::Signed(value) => u64::try_from(*value).ok()?,
            _ => return None,
        };
        Some(Duration::from_micros(micros))
    }

    fn check_write(
        &self,
        deadlines: &WriteDeadlines,
    ) -> error::Result<Option<(Instant, WriteTimeout)>> {
        if (self.disconnected)() {
            return Err(crate::OutputError(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "connection closed during write",
            ))
            .into());
        }
        let earliest = deadlines.earliest();
        if let Some((deadline, reason)) = earliest {
            if Instant::now() >= deadline {
                return Err(reason.error());
            }
        }
        Ok(earliest)
    }
}
