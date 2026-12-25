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

use binding::StatementContext;
use catalog_types::Table;
use physical_plan::write::WriteOperation;
use sql_types::SqlType;

use binding::state::Binder;
use crate::{TableReference, WriteSource};

mod view;
pub(crate) use view::{ViewCommand, WriteView, ViewCheck, WriteInput};

pub use binding::WriteKind;
pub use plan_builder::{ColumnDefault, WriteColumn};

/// Only a stored destination owns a scan binding. A view with an
/// INSTEAD OF trigger owns its output layout and its trigger descriptors.
pub(crate) enum ModifyTarget<T> {
    Table(T),
    View(std::sync::Arc<TriggerView>),
}

pub(crate) struct TriggerView {
    pub join: Option<Box<crate::rows::JoinedView>>,
    pub metadata: Table,
    pub name: String,
    pub layout: sql_types::RowLayout,
    pub triggers: Vec<catalog::TriggerDescriptor>,
    pub defaults: Vec<Option<std::sync::Arc<query::Expr>>>,
}

impl<T> ModifyTarget<T> {
    pub fn stored(&self) -> error::Result<&T> {
        match self {
            Self::Table(table) => Ok(table),
            Self::View(_) => Err(sql_error::unsupported()),
        }
    }
}

pub(crate) struct WriteTable<T> {
    pub via_view: bool,
    pub base_reads: Option<catalog::ColumnAccess>,
    pub views: Vec<WriteView>,
    pub access: Option<catalog::ColumnAccess>,
    pub virtuals: query::VirtualColumns,
    pub handle: ModifyTarget<T>,
    pub catalog: Table,
    pub columns: Vec<WriteColumn>,
}

impl<T> WriteTable<T> {
    /// A joined modification binds its source separately. Its generated
    /// single-row predicate uses a private name for the same storage slot.
    pub(crate) fn bind_heap_locator(&mut self, column: catalog_types::Column) {
        if let Some(field) = self.catalog.columns.iter_mut().find(|c| c.id == column.id) {
            *field = column;
        } else {
            self.catalog.columns.push(column);
        }
    }

    pub(crate) fn row_details<I: Iterator<Item = u64>>(&self, modified: impl FnOnce() -> I) -> crate::diagnostic::RowDetails {
        use crate::diagnostic::RowDetails;
        let access = if self.via_view {
            &self.base_reads
        } else {
            &self.access
        };
        let Some(access) = access else { return RowDetails::All };
        RowDetails::restricted(access, &self.catalog.columns, modified())
    }
}

#[derive(Clone, Copy, Default)]
pub(crate) struct InsertStats {
    pub inputs: u64,
    pub batches: u64,
    pub inserted: u64,
    pub conflicts: u64,
    pub rejected: u64,
}

// A command group can reopen the same write for each producer row. Only
// count active batches, excluding time spent executing sibling commands.
#[derive(Default)]
pub(crate) struct WriteTiming {
    first: Option<std::time::Duration>,
    total: std::time::Duration,
    ran: bool,
}

impl WriteTiming {
    pub(crate) fn batch(&mut self, elapsed: std::time::Duration, delivered: bool) {
        self.ran = true;
        self.total += elapsed;
        if delivered && self.first.is_none() {
            self.first = Some(self.total);
        }
    }

    pub(crate) fn elapsed(&self) -> Option<[std::time::Duration; 2]> {
        self.ran.then(|| [self.first.unwrap_or(self.total), self.total])
    }
}

/// A single invocation. Empty inputs reach startup at end of scan.
pub(crate) struct Interval {
    start: std::time::Instant,
    first: Option<std::time::Duration>,
}

impl Interval {
    pub(crate) fn start() -> Self {
        Self { start: std::time::Instant::now(), first: None }
    }

    pub(crate) fn delivered(&mut self) {
        if self.first.is_none() {
            self.first = Some(self.start.elapsed());
        }
    }

    pub(crate) fn finish(self) -> [std::time::Duration; 2] {
        let total = self.start.elapsed();
        [self.first.unwrap_or(total), total]
    }
}

#[derive(Default)]
pub(crate) struct ImageClocks {
    pub leaves: Vec<ImageTiming>,
    pub append: ImageTiming,
}

/// Each physical input keeps its own totals across cursor reopens.
#[derive(Default)]
pub(crate) struct ImageIo(std::cell::RefCell<Vec<Option<executor::ScanIo>>>);

impl ImageIo {
    pub(crate) fn record(&self, slot: usize, sample: executor::ScanIo) {
        let mut inputs = self.0.borrow_mut();
        if inputs.len() <= slot {
            inputs.resize(slot + 1, None);
        }
        let total = inputs[slot].get_or_insert_default();
        *total += sample;
    }

    pub(crate) fn get(&self, slot: usize) -> Option<executor::ScanIo> {
        self.0.borrow().get(slot).copied().flatten()
    }
}

#[derive(Default)]
pub(crate) struct ImageTiming {
    loops: u64,
    startup: std::time::Duration,
    total: std::time::Duration,
}

impl ImageTiming {
    pub(crate) fn record(&mut self, [startup, total]: [std::time::Duration; 2]) {
        self.loops += 1;
        self.startup += startup;
        self.total += total;
    }

    pub(crate) fn elapsed(&self, loops: u64) -> Option<[u64; 2]> {
        if self.loops != loops || loops == 0 {
            return None;
        }
        Some([self.startup.as_nanos().try_into().ok()?, self.total.as_nanos().try_into().ok()?])
    }
}

/// Preserve the original qualifications separately from the view filters
/// and internal locator probes which will be combined during lowering.
#[derive(Default)]
pub(crate) struct WriteTerms {
    pub insert: std::cell::Cell<InsertStats>,
    pub merge_changed: u64,
    pub scoped: bool,
    pub timing: Option<Box<WriteTiming>>,
    pub images: std::cell::Cell<executor::ImageStats>,
    pub scan_times: Option<std::cell::RefCell<ImageClocks>>,
    pub scan_io: Option<ImageIo>,
    pub leaf_images: std::cell::RefCell<Vec<executor::ImageStats>>,
    pub source: Option<Box<crate::session::WriteSourcePlan>>,
    pub view_filters: Option<std::rc::Rc<crate::session::ViewFilters>>,
    pub view_input: Option<Box<crate::session::ViewInput>>,
    pub view_join: Option<Box<std::cell::RefCell<crate::session::ViewJoinMetrics>>>,
    pub alias: Option<String>,
    pub inheritance_range: Option<String>,
    pub filter: Vec<query::Predicate>,
    pub values: Vec<(u64, query::Expr)>,
}

impl WriteTerms {
    pub(crate) fn finish_insert(&self, inputs: usize) {
        let mut stats = self.insert.get();
        stats.batches += 1;
        stats.inputs += inputs as u64;
        self.insert.set(stats);
    }
}

pub(crate) struct CompiledWrite<T> {
    pub terms: Option<Box<WriteTerms>>,
    pub details: crate::diagnostic::RowDetails,
    pub table: ModifyTarget<T>,
    pub kind: WriteKind,
    pub(crate) operation: WriteOperation,
    /// OLD rows may come from a subset of the target. Keep every leaf
    /// available to route NEW rows after assignments and BEFORE triggers.
    pub(crate) scan_slots: Option<Vec<usize>>,
    pub(crate) delete_key: Option<PrimaryKeyLookup>,
    pub(crate) checks: Vec<ViewCheck>,
    pub(crate) visibility: Vec<ViewCheck>,
    pub(crate) views: Vec<WriteView>,
    pub(crate) access: Option<catalog::ColumnAccess>,
    parameter_types: std::collections::BTreeMap<usize, SqlType>,
}

#[derive(Clone, Copy)]
pub(crate) struct PrimaryKeyLookup {
    pub column: u64,
    pub value: i64,
}

impl PrimaryKeyLookup {
    fn bind(write: &query::BoundWrite) -> Option<Self> {
        let query::BoundWrite::Delete(query::DeleteRows { filter }) = write else { return None };
        // The executor rechecks all qualifications, including view
        // security conditions. Only propagate an equality to the probe.
        filter.iter().find_map(|predicate| {
            let query::Predicate::Compare {
                left: query::Expr::Column(query::ColumnRef::Column(var)),
                right: query::Expr::SignedInteger { value, .. }, operator, ..
            } = predicate else { return None };
            if optimizer::access::key_comparison(*operator) != Some(query::Comparison::Eq)
                || !var.column_type.sql_type.is_signed_integer() { return None; }
            Some(Self { column: var.catalog_id()?.0, value: *value })
        })
    }
}

pub(crate) fn plan_write(
    write: query::BoundWrite,
    columns: &[WriteColumn],
) -> Result<plan_builder::BuiltWrite, plan_builder::PlanBuildError> {
    let keys = columns.iter().filter_map(|column| {
        Some((column.key_position?, column.id, &column.sql_type))
    });
    plan_builder::build_write(optimizer::access::optimize_write(write, keys), columns)
}

pub fn prepare_write<T>(
    resolver: ::catalog::Resolver<'_, '_>,
    statement: WriteSource<'_>, parameters: binding::state::Parameters<'_>,
    resolve: impl FnOnce(TableReference<'_>, &WriteKind) -> error::Result<WriteTable<T>>,
) -> error::Result<CompiledWrite<T>> {
    prepare_action(resolver, statement, parameters, resolve, false)
}

pub(crate) fn prepare_action<T>(
    resolver: ::catalog::Resolver<'_, '_>,
    statement: WriteSource<'_>, parameters: binding::state::Parameters<'_>,
    resolve: impl FnOnce(TableReference<'_>, &WriteKind) -> error::Result<WriteTable<T>>,
    conflict: bool,
) -> error::Result<CompiledWrite<T>> {
    let target = binding::write_target(statement.node).ok_or_else(sql_error::unsupported)?;
    let table = resolve((&target.source).into(), &target.kind)
        .map_err(|error| locate_target(target.source, error))?;
    let bound = bind_action(resolver, statement, parameters, &target, &table)?;
    lower_action(resolver, statement, target.kind, table, bound, conflict)
}

pub(crate) fn bind_action<T>(
    resolver: ::catalog::Resolver<'_, '_>, statement: WriteSource<'_>,
    parameters: binding::state::Parameters<'_>, target: &binding::WriteTarget<'_>, table: &WriteTable<T>,
) -> error::Result<query::BoundWrite> {
    let WriteSource { node, source, settings } = statement;
    let input = table.views.last().map_or(&table.catalog, |v| &v.metadata);
    let context = StatementContext {
        target: Some(input),
        query: settings.binding(&input.schema, false),
        safe_updates: false,
    };
    let snapshot = Binder::new(resolver, parameters);
    let bound = target.bind(node, source, context, &snapshot)?.ok_or_else(sql_error::unsupported)?;
    if let Some(access) = &table.access {
        check_write_columns(access, &bound, input)?;
    }
    Ok(bound)
}

pub(crate) fn read_only_rowid() -> error::Error {
    sql_error::Diagnostic::error(
        sql_error::SqlState::GENERATED_ALWAYS, r#"column "_rowid" is read-only"#,
    ).into()
}

pub(crate) fn lower_action<T>(
    resolver: ::catalog::Resolver<'_, '_>, statement: WriteSource<'_>, kind: WriteKind,
    mut table: WriteTable<T>, mut bound: query::BoundWrite, conflict: bool,
) -> error::Result<CompiledWrite<T>> {
    let WriteSource { node, settings, .. } = statement;
    let mut terms = settings.explain_write.map(|options| Box::new(WriteTerms {
        scan_times: (options.analyze && options.timing).then(Default::default),
        scan_io: (options.analyze && (options.io || engine::io_timing_enabled())).then(Default::default),
        ..Default::default()
    }));
    if let Some(terms) = &mut terms {
        if matches!(kind,WriteKind::Insert) {
            terms.alias = node.insert_target_alias().map(std::str::from_utf8).transpose()?.map(str::to_owned);
        }
        if let Some(filter) = bound.filter() {
            terms.filter = filter.to_vec();
            if !table.views.is_empty() {
                for pred in &mut terms.filter {
                    pred.substitute_columns(&mut |var, level| {
                        if level != 0 { return None; }
                        rewrite::ViewProjection::base_field(&table.views, var.catalog_id()?.0)
                    });
                }
            }
        }
    }
    let mut checks = rewrite::ViewChecks::default();
    let mut layers = table.views.iter().rev().peekable();
    while let Some(view) = layers.next() {
        let destination = layers.peek().map_or(&table.catalog, |v| &v.metadata);
        view.project_and_authorize(resolver, destination, &mut bound, &mut checks, conflict)?;
    }
    // Check the destination after applying view mappings. A view may
    // rename the storage key, and its first ordinary attribute also has ID 1.
    if matches!(table.handle, ModifyTarget::Table(_))
        && table.columns.first().is_some_and(|c| c.id == catalog_types::ROWID_COLUMN)
    {
        let writes_key = |a: &query::Assignment| a.column.0 == catalog_types::ROWID_COLUMN;
        let assigned = match &bound {
            query::BoundWrite::Insert(query::InsertValues { rows, .. }) => rows.iter().flatten().any(writes_key),
            query::BoundWrite::Update(query::UpdateRows { assignments, .. }) => assignments.iter().any(writes_key),
            query::BoundWrite::Delete(_) => false,
        };
        if assigned {
            return Err(read_only_rowid());
        }
    }
    // Validate the base attributes after view projection. Reject even a
    // zero-row update of catalog fields not exposed by the typed editor.
    if table.catalog.id == catalog::RELATION_CATALOG {
        let query::BoundWrite::Update(query::UpdateRows { assignments, .. }) = &bound else {
            return Err(sql_error::unsupported());
        };
        if assignments.iter().any(|a| !table.catalog.columns.iter().any(|c|
            c.id == a.column.0 && matches!(c.name.as_slice(), b"reltuples" | b"relpages"))) {
            return Err(sql_error::unsupported());
        }
    }
    let visibility = checks.visibility;
    let checks = ViewCheck::compile(checks.options, &table.columns, &table.virtuals, resolver)?;
    let details = table.row_details(|| bound.target_list().iter().map(|a| a.column.0));
    if table.columns.iter().any(|column| matches!(column.default, ColumnDefault::Identity { .. })) {
        apply_identity_override(&table, &mut bound, node.identity_override())?;
    }
    rewrite::expand_write(&mut bound, &table.virtuals);
    // Binding preserves assignment order. PostgreSQL rejects a second
    // assignment to the same column once the full statement is resolved.
    if let query::BoundWrite::Update(query::UpdateRows { assignments, .. }) = &bound {
        let mut seen = std::collections::HashSet::new();
        for assignment in assignments {
            let id = assignment.column.0;
            if !seen.insert(id) {
                return Err(duplicate_assignment(&table.catalog, id));
            }
        }
    }
    if let Some(terms) = &mut terms {
        for a in bound.target_list() {
            if let query::AssignmentValue::Scalar(e) = &a.value {
                terms.values.push((a.column.0, e.clone()));
            }
        }
    }
    if let (ModifyTarget::View(view), query::BoundWrite::Update(query::UpdateRows { filter, .. })) = (&mut table.handle, &bound) {
        if let Some(join) = std::sync::Arc::get_mut(view).and_then(|v| v.join.as_deref_mut()) {
            join.push_filter(filter)?;
        }
    }
    let delete_key = PrimaryKeyLookup::bind(&bound);
    let plan_builder::BuiltWrite { operation, parameter_types } = plan_write(bound, &table.columns)?;
    check_default_privileges(resolver, &table.columns)?;
    Ok(CompiledWrite {
        terms,
        scan_slots: None,
        delete_key,
        visibility: ViewCheck::compile(visibility, &table.columns, &table.virtuals, resolver)?,
        checks,
        details,
        views: table.views,
        access: table.access,
        table: table.handle,
        kind,
        operation,
        parameter_types,
    })
}

pub(crate) fn check_default_privileges(resolver: catalog::Resolver<'_, '_>, columns: &[WriteColumn]) -> error::Result<()> {
    // Lowering instantiates only defaults that a VALUES row or an explicit
    // DEFAULT assignment actually uses. An overridden default needs no grant.
    for column in columns {
        if let ColumnDefault::Expression { value, program } = &column.default {
            if program.get().is_some() {
                for oid in value.called_functions() {
                    resolver.require_execute(oid)?;
                }
            }
        }
    }
    Ok(())
}

fn duplicate_assignment(table: &Table, id: u64) -> error::Error {
    let Some(column) = table.columns.iter().find(|c| c.id == id) else {
        return sql_error::invalid_row();
    };
    let name = String::from_utf8_lossy(&column.name);
    sql_error::Diagnostic::error(
        sql_error::SqlState::SYNTAX_ERROR,
        format!(r#"multiple assignments to same column "{name}""#),
    ).into()
}

/// Check the statement's own references before expanding generated
/// expressions or filling omitted columns with defaults.
fn check_write_columns(access: &catalog::ColumnAccess, write: &query::BoundWrite, schema: &Table) -> error::Result<()> {
    use sql_types::postgres::acl::Privileges;
    let mut reads = std::collections::BTreeSet::new();
    let filter = match write {
        query::BoundWrite::Insert(query::InsertValues { rows, .. }) => {
            for assignment in rows.iter().flatten() {
                access.require(assignment.column.0, Privileges::INSERT)?;
            }
            return Ok(());
        }
        query::BoundWrite::Update(query::UpdateRows { filter, assignments }) => {
            for assignment in assignments {
                access.require(assignment.column.0, Privileges::UPDATE)?;
                for expr in assignment.value.expressions() {
                    expr.read_columns(&mut reads);
                }
            }
            filter
        }
        query::BoundWrite::Delete(query::DeleteRows { filter }) => filter,
    };
    for predicate in filter {
        predicate.for_each_child(|expr| {
            expr.read_columns(&mut reads);
        });
    }
    for id in reads {
        // Generated key equality is internal to a joined write. User
        // references have already been checked on the source query.
        if !schema.columns.iter().any(|c| c.id == id && c.name == crate::rows::HEAP_LOCATOR.as_bytes()) {
            access.require(id, Privileges::SELECT)?;
        }
    }
    Ok(())
}

fn apply_identity_override<T>(
    table: &WriteTable<T>, write: &mut query::BoundWrite, overriding: Option<parser::IdentityOverride>,
) -> error::Result<()> {
    let insert = matches!(write, query::BoundWrite::Insert(_));
    let check = |assignment: &mut query::Assignment| -> error::Result<()> {
        if !matches!(assignment.value, query::AssignmentValue::Default) {
            let slot = table.columns.iter().position(|c| c.id == assignment.column.0)
                .ok_or_else(sql_error::invalid_row)?;
            if let ColumnDefault::Identity { always } = table.columns[slot].default {
                match overriding {
                    Some(parser::IdentityOverride::User) => {
                        assignment.value = query::AssignmentValue::Default;
                        return Ok(());
                    }
                    Some(parser::IdentityOverride::System) => return Ok(()),
                    None if !always => return Ok(()),
                    None => {}
                }
                let column = table.catalog.columns.iter().find(|c| c.id == assignment.column.0)
                    .ok_or_else(sql_error::invalid_row)?;
                let name = String::from_utf8_lossy(&column.name);
                let message = if insert {
                    format!(r#"cannot insert a non-DEFAULT value into column "{name}""#)
                } else {
                    format!(r#"column "{name}" can only be updated to DEFAULT"#)
                };
                let mut report = sql_error::Diagnostic::error(sql_error::SqlState::GENERATED_ALWAYS, message);
                report.detail = Some(format!(r#"Column "{name}" is an identity column defined as GENERATED ALWAYS."#));
                if insert {
                    report.hint = Some("Use OVERRIDING SYSTEM VALUE to override.".into());
                }
                return Err(report.into());
            }
        }
        Ok(())
    };
    match write {
        query::BoundWrite::Insert(query::InsertValues { rows, .. }) => rows.iter_mut().flatten().try_for_each(check),
        query::BoundWrite::Update(query::UpdateRows { assignments, .. }) => assignments.iter_mut().try_for_each(check),
        query::BoundWrite::Delete(_) => Ok(()),
    }
}

impl<T> CompiledWrite<T> {
    /// A paused writable CTE captures the same OLD images as a direct write.
    pub(crate) fn statement_rows<'w, 'a>(
        &'w self,
        writer: &'w mut crate::rows::Writer<'a>,
        eval: physical_expr::EvalContext<'w>,
    ) -> crate::rows::write::StatementRows<'w, 'a> {
        let mut rows = writer.statement(&self.checks, eval);
        rows.scan_slots = self.scan_slots.as_deref();
        rows.terms = self.terms.as_deref();
        rows.delete_key = self.delete_key;
        rows
    }

    /// PostgreSQL counts rows matched by UPDATE even when no value changed.
    pub(crate) fn affected(&self, (matched, changed): (u64, u64)) -> u64 {
        match self.kind {
            WriteKind::Update => matched,
            WriteKind::Insert | WriteKind::Delete => changed,
        }
    }

    pub fn parameter_types(&self, count: usize) -> Vec<Option<SqlType>> {
        (0..count).map(|slot| self.parameter_types.get(&slot).cloned()).collect()
    }

    /// The last fields of a joined input are source values referenced by
    /// RETURNING. They belong to the returned image, not the mutation.
    pub(crate) fn execute_joined(
        &self, writer: &mut crate::rows::Writer<'_>, storage: &catalog::Relation,
        parameters: &[values::ScalarValue], source_width: usize,
        eval: physical_expr::EvalContext<'_>, control: executor::ExecContext<'_>,
    ) -> error::Result<(u64, u64)> {
        let (leaf, parameters) = if storage.is_partitioned() && !matches!(self.kind, WriteKind::Insert) {
            let (oid, fields) = split_routed_input(parameters)?;
            (Some(oid), fields)
        } else {
            (None, parameters)
        };
        let split = parameters.len().checked_sub(source_width).ok_or_else(sql_error::invalid_row)?;
        let (mutation, captured) = parameters.split_at(split);
        let before = writer.returned.as_ref().map_or(0, Vec::len);
        let mut rows = writer.statement(&self.checks, eval);
        rows.source_leaf = leaf;
        rows.terms = self.terms.as_deref();
        rows.delete_key = self.delete_key;
        let result = executor::WriteState {
            operation: &self.operation, writer: &mut rows, storage, eval, control,
        }.execute(mutation, executor::WriteBatch::All)?;
        if captured.is_empty() { return Ok(result); }
        let images = writer.returned.as_mut().ok_or_else(sql_error::invalid_row)?;
        for image in &mut images[before..] {
            let mut values = image.row.values().to_vec();
            values.extend_from_slice(captured);
            image.row = values::Row::from_values(values);
        }
        Ok(result)
    }

    pub fn execute(
        &self, writer: &mut crate::rows::Writer<'_>, storage: &catalog::Relation, parameters: &[values::ScalarValue],
        eval: physical_expr::EvalContext<'_>, control: executor::ExecContext<'_>,
    ) -> error::Result<(u64, u64)> {
        self.execute_batch(writer, storage, parameters, eval, control, executor::WriteBatch::All)
    }

    pub(crate) fn execute_batch(
        &self, writer: &mut crate::rows::Writer<'_>, storage: &catalog::Relation, parameters: &[values::ScalarValue],
        eval: physical_expr::EvalContext<'_>, control: executor::ExecContext<'_>, batch: executor::WriteBatch<'_>,
    ) -> error::Result<(u64, u64)> {
        let mut rows = self.statement_rows(writer, eval);
        executor::WriteState {
            operation: &self.operation, writer: &mut rows, storage, eval, control,
        }.execute(parameters, batch)
    }
}

/// The heap locator is local to its source relation. Joined writes on a
/// family or partition tree carry the source OID after all user inputs.
pub(crate) fn split_routed_input(row: &[values::ScalarValue]) -> error::Result<(catalog::Oid, &[values::ScalarValue])> {
    let (oid, fields) = row.split_last().ok_or_else(sql_error::invalid_row)?;
    let id = oid.as_i64().map_err(physical_expr::Error::from)?.ok_or_else(sql_error::invalid_row)?;
    Ok((catalog::Oid(id.try_into().map_err(|_| sql_error::invalid_row())?), fields))
}

pub(crate) fn locate_target(name: parser::query::NamedTable<'_>, error: error::Error) -> error::Error {
    match error.downcast::<sql_error::Diagnostic>() {
        Ok(report) if report.state == sql_error::SqlState::UNDEFINED_TABLE && report.position.is_none() => {
            report.at_offset(name.schema.unwrap_or(name.name).span().start).into()
        }
        Ok(report) => report.into(),
        Err(error) => error,
    }
}
