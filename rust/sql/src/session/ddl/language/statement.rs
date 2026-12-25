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

//! Adapt caller parameters and consumption limits to a native read or write.
//! Prepared reads own their snapshot and bindings, including across re-entrant
//! loop bodies. Only OPEN transfers ownership to the session's portal table.
use super::*;
use crate::session::{environment::Environment, output_batch_size, point_reads, ReadPlan};
use sql_spi::{
    Arguments, Bind, Column, CommandKind, Demand, Executed, Output, Plan, Purpose, Row, Statements, StreamMode,
};
use std::{num::NonZeroUsize, sync::Arc};

pub(super) fn columns(columns: &[crate::SelectColumn]) -> error::Result<Vec<Column>> {
    columns
        .iter()
        .map(|c| {
            Ok((
                std::str::from_utf8(&c.name)?.to_owned(),
                c.descriptor.sql_type.clone(),
            ))
        })
        .collect()
}

fn mode(args: &Arguments) -> Parameters<'_> {
    if args.types.is_empty() {
        Parameters::Simple
    } else {
        Parameters::Prepared(&args.types)
    }
}

fn sql_context(error: error::Error, source: &[u8]) -> error::Error {
    spi::annotate(error, |report| {
        let sql = String::from_utf8_lossy(source);
        if let Some(position) = report.position.take() {
            report.internal_query = Some(Box::new(sql_error::InternalQuery {
                sql: sql.into_owned(),
                position,
            }));
        } else {
            spi::add_context(report, format!(r#"SQL statement "{}""#, sql.trim_end()));
        }
    })
}

// Cursor commands may follow empty SQL statements. Report positions in the
// complete original source, including errors deferred until the first pull.
fn shift_position(error: error::Error, prefix: usize) -> error::Error {
    if prefix == 0 {
        return error;
    }
    spi::annotate(error, |report| {
        if let Some(pos) = &mut report.position {
            *pos += prefix;
        }
    })
}

/// Immutable, row-independent SQL. No caller, snapshot or first parameter
/// values may escape through this object.
struct ScalarPlan {
    expression: physical_expr::PreparedExpression,
    ids: Vec<usize>,
    columns: Vec<Column>,
}

/// One session owns these immutable plans. Retention is optional and
/// independently capped so it cannot consume a later query's working memory.
#[derive(Default)]
pub(in crate::session) struct ScalarPlans(RefCell<Option<PlanSet>>);

struct PlanSet {
    settings: variables::PlanSettings,
    generation: u64,
    entries: Vec<Arc<SavedScalar>>,
    memory: executor::MemoryBudget,
}

struct SavedScalar {
    routine: (Oid, Oid),
    _charge: executor::Reservation,
    source: Box<[u8]>,
    parameters: Vec<Option<SqlType>>,
    resolution: Resolution,
    plan: Arc<ScalarPlan>,
}

// A variable may shadow a column or another variable at the same SQL text.
// Capture the decisions made by the parser, including unresolved names.
#[derive(Clone, Default, PartialEq)]
struct Resolution {
    preference: Option<sql_types::query::NameConflict<'static>>,
    lookups: Vec<Option<usize>>,
    names: Option<Vec<String>>,
    expanded: bool,
}

impl Resolution {
    fn policy(mode: sql_types::query::NameConflict<'_>) -> sql_types::query::NameConflict<'static> {
        use sql_types::query::NameConflict::*;
        match mode {
            Error(_) => Error(""),
            PreferColumn => PreferColumn,
            PreferParameter => PreferParameter,
        }
    }
}

impl ScalarPlans {
    fn find(
        &self, settings: &variables::SessionSettings, generation: u64,
        routine: (Oid, Oid), sql: &[u8],
    ) -> Option<Arc<SavedScalar>> {
        let mut slot = self.0.borrow_mut();
        let set = slot.as_ref()?;
        if generation != set.generation || !set.settings.matches(settings) {
            *slot = None;
            return None;
        }
        set.entries.iter().find(|p| p.routine == routine && &*p.source == sql).cloned()
    }

    fn save(
        &self, settings: &variables::SessionSettings, generation: u64, routine: (Oid, Oid),
        sql: &[u8], parameters: Vec<Option<SqlType>>, resolution: Resolution, plan: &Arc<ScalarPlan>,
    ) {
        let mut slot = self.0.borrow_mut();
        let set = slot.get_or_insert_with(|| PlanSet {
            settings: settings.plan_settings(), generation, entries: Vec::new(),
            memory: executor::MemoryBudget::new(256 * 1024, None),
        });
        // Preparation can reenter SQL. Never publish into another environment.
        if generation != set.generation || !set.settings.matches(settings) {
            return;
        }
        set.entries.retain(|p| p.routine != routine || &*p.source != sql);
        if set.entries.len() >= 32 {
            return;
        }
        let names = resolution.names.iter().flatten()
            .map(|s| size_of::<String>() + s.capacity()).sum::<usize>();
        let bytes = size_of::<SavedScalar>() + size_of::<ScalarPlan>() + sql.len() + names
            + resolution.lookups.capacity() * size_of::<Option<usize>>()
            + plan.expression.retained_bytes() + plan.ids.capacity() * size_of::<usize>()
            + plan.columns.iter().map(|(name, _)| size_of::<Column>() + name.capacity()).sum::<usize>()
            + parameters.capacity() * size_of::<Option<SqlType>>();
        let mut charge = set.memory.reserve();
        if charge.grow(bytes).is_ok() {
            set.entries.push(Arc::new(SavedScalar {
                routine, _charge: charge, source: sql.into(), parameters, resolution, plan: plan.clone(),
            }));
        }
    }
}

impl SavedScalar {
    // Replay every simple-name lookup, including negative results. IDs are
    // local to this binding and cannot be treated as language variable slots.
    fn rebind(&self, locals: &mut dyn sql_spi::Parameters) -> error::Result<Option<Row>> {
        let shape = &self.resolution;
        let Some(names) = &shape.names else { return Ok(None) };
        if shape.preference != Some(Resolution::policy(locals.conflict())) {
            return Ok(None);
        }
        for (name, id) in names.iter().zip(&shape.lookups) {
            if locals.resolve(&[name]) != *id {
                return Ok(None);
            }
        }
        let mut values = Row::with_capacity(self.parameters.len());
        for (id, expected) in self.plan.ids.iter().zip(&self.parameters) {
            let (ty, value) = locals.value(*id)?;
            if expected.as_ref() != Some(&ty) {
                return Ok(None);
            }
            values.push(value);
        }
        Ok(Some(values))
    }
}

/// A point read keeps only a template for this invocation. Each execution
/// must lock and authorize the table again against the new query snapshot.
pub(super) struct SavedPoint {
    generation: u64,
    source: Box<[u8]>,
    settings: crate::CompileSettings,
    resolution: Resolution,
    table: String,
    plan: Arc<ReadPlan>,
}

impl SavedPoint {
    fn matches(
        &self, query: crate::QuerySource<'_>, generation: u64,
        resolution: &Resolution, ty: &SqlType,
    ) -> bool {
        self.generation == generation && self.source.as_ref() == query.source
            && self.settings == query.settings && self.plan.parameter_type(0) == Some(ty)
            && &self.resolution == resolution
    }
}

// Execution services and their control flags belong to this invocation.
// Only the immutable SQL plan can be shared by different invocations.
struct ScalarExecution<'a, 'call> {
    calls: &'a functions::Calls<'call>,
    context: physical_expr::EvalContext<'a>,
    plan: Arc<ScalarPlan>,
    initial: Row,
    generation: &'a std::cell::Cell<u64>,
    epoch: u64,
}

impl<'a, 'call> ScalarExecution<'a, 'call> {
    fn bind(host: &'a Invocation<'call, '_>, plan: Arc<ScalarPlan>, initial: Row) -> Self {
        let calls = host.expression_calls.get_or_init(|| {
            Box::new(functions::Calls::new(host.session, host.expression_access)
                .with_settings(host.run.settings)
                .with_control(host.run.control.execution()))
        });
        // PreparedExpression excludes SQL routine bodies that emit notices.
        Self {
            calls,
            context: physical_expr::EvalContext {
                interrupt_poll: Some(&host.interrupt_poll),
                ..calls.context()
            },
            plan,
            initial,
            generation: &host.expression_epoch,
            epoch: host.expression_epoch.get(),
        }
    }

    fn evaluate(&self, values: &[ScalarValue]) -> error::Result<ScalarValue> {
        self.plan.expression.evaluate(values, &self.context)
            .map_err(|error| self.calls.execution_error(error.into()))
    }
}

impl sql_spi::LazyEvaluator for ScalarExecution<'_, '_> {
    fn try_evaluate_with<'a>(
        &self,
        fetch: &'a dyn Fn(usize) -> Option<&'a ScalarValue>,
    ) -> error::Result<Option<ScalarValue>> {
        if self.epoch != self.generation.get() {
            return Ok(None);
        }
        self.plan.expression.evaluate_lazy(fetch, &self.context)
            .map(Some).map_err(|error| self.calls.execution_error(error.into()))
    }
}

impl Plan for ScalarExecution<'_, '_> {
    fn lazy_evaluator(&self) -> Option<&dyn sql_spi::LazyEvaluator> {
        self.plan.expression.can_skip_parameters().then_some(self)
    }

    fn columns(&self) -> &[Column] {
        &self.plan.columns
    }

    fn parameterized(&self) -> bool {
        !self.initial.is_empty()
    }

    fn constant(&self) -> bool {
        self.initial.is_empty()
    }

    fn expression_parameters(&self) -> Option<&[usize]> {
        Some(&self.plan.ids)
    }

    fn try_evaluate(&self, values: &[ScalarValue]) -> error::Result<Option<ScalarValue>> {
        if self.epoch != self.generation.get() {
            return Ok(None);
        }
        self.evaluate(values).map(Some)
    }

    fn read(&self, demand: Demand) -> error::Result<Output> {
        let value = self.evaluate(&self.initial)?;
        Ok(Output {
            processed: 1,
            first: (!matches!(demand, Demand::Discard)).then(|| vec![value]),
        })
    }

    fn stream(&self, _: StreamMode, receive: &mut dyn FnMut(Row) -> error::Result<bool>) -> error::Result<()> {
        receive(vec![self.evaluate(&self.initial)?])?;
        Ok(())
    }

    fn open(self: Box<Self>, _: &str, _: &[u8], _: Option<bool>, _: bool) -> error::Result<u64> {
        // OPEN requires Purpose::Cursor, whose preparation keeps the full query.
        Err(sql_error::unsupported())
    }
}

struct Prepared<'a, 'call, 'tx> {
    host: &'a Invocation<'call, 'tx>,
    env: Environment<'a>,
    snapshot: engine::Snapshot,
    bindings: RefCell<Vec<crate::rows::Binding>>,
    locator: Option<catalog::RelationVersion>,
    plan: ReadPlan,
    columns: Vec<Column>,
    args: Arguments,
    constant: bool,
    prefix: usize,
}

impl Prepared<'_, '_, '_> {
    // Bindings belong to the prepared plan between executions. Lend them to
    // Access for a pull, including while its receiver runs nested statements.
    fn with_access<T>(
        &self,
        execute: impl FnOnce(&Access<'_>) -> error::Result<T>,
    ) -> error::Result<T> {
        // The constant flag controls error context only. A general read
        // can still execute SQL outside its target list.
        self.host.invalidate_expressions();
        let mut bindings = self
            .bindings
            .try_borrow_mut()
            .map_err(|_| sql_error::invalid_row())?;
        let mut access = self.env.access_at(self.snapshot.clone());
        access.bindings = RefCell::new(std::mem::take(&mut *bindings));
        let result = execute(&access);
        *bindings = access.bindings.into_inner();
        result
    }
}

impl Plan for Prepared<'_, '_, '_> {
    fn columns(&self) -> &[Column] {
        &self.columns
    }
    fn parameterized(&self) -> bool {
        !self.args.values.is_empty()
    }
    fn constant(&self) -> bool {
        self.constant
    }

    fn expression_parameters(&self) -> Option<&[usize]> {
        None
    }

    fn try_evaluate(&self, _: &[ScalarValue]) -> error::Result<Option<ScalarValue>> {
        Err(sql_error::invalid_row())
    }

    fn read(&self, demand: Demand) -> error::Result<Output> {
        self.with_access(|access| {
            spi::read(
                self.host.session,
                access,
                &self.plan,
                &self.args.values,
                demand,
                self.host.pending.borrow_mut().as_deref_mut(),
                self.host.run,
            )
        })
    }

    fn stream(
        &self,
        mode: sql_spi::StreamMode,
        receive: &mut dyn FnMut(Row) -> error::Result<bool>,
    ) -> error::Result<()> {
        self.with_access(|access| {
            let reentrant = matches!(mode, sql_spi::StreamMode::Reentrant);
            let host = self.host;
            let spi = spi::Spi::new(
                host.session,
                access,
                host.run,
                host.pending.borrow().is_some(),
            );
            let limit = output_batch_size(&self.plan, access)?;
            spi.query(&self.plan, &self.args.values, |mut batches| {
                let mut request = if reentrant {
                    limit.min(NonZeroUsize::new(10).unwrap())
                } else {
                    limit
                };
                while let Some(batch) = batches.next_batch(request)? {
                    host.run.control.check()?;
                    if reentrant {
                        spi.publish(host.pending.borrow_mut().as_deref_mut())
                    }
                    for row in batch {
                        if !receive(row)? {
                            return Ok(());
                        }
                    }
                    if reentrant {
                        request = limit.min(NonZeroUsize::new(50).unwrap())
                    }
                }
                Ok(())
            })?;
            spi.publish(host.pending.borrow_mut().as_deref_mut());
            Ok(())
        })
        .map_err(|error| shift_position(error, self.prefix))
    }

    fn open(self: Box<Self>, name: &str, source: &[u8], scroll: Option<bool>, pinned: bool) -> error::Result<u64> {
        let Self {
            host,
            env,
            snapshot,
            bindings,
            plan,
            args,
            locator,
            ..
        } = *self;
        host.invalidate_expressions();
        let mut access = env.access_at(snapshot);
        access.bindings = bindings;
        host.session.portals.open_query(
            name,
            source,
            plan,
            args.values,
            access,
            locator,
            scroll,
            pinned,
            host.run.control,
        )
    }
}

impl Invocation<'_, '_> {
    // Catalog lookups may see newer DDL, but query rows obey the caller's
    // isolation level. Stable functions keep the invoking statement's view.
    fn query_access<'a>(&self, env: &'a Environment<'_>) -> error::Result<Access<'a>> {
        let snapshot = match (self.caller_snapshot, &self.session.worker) {
            (Some(snapshot), _) => snapshot.clone(),
            (None, Some(worker)) => worker.snapshot.clone(),
            (None, None) => self.session.instance.engine().snapshot(Some(self.ddl.storage().transaction()))?,
        };
        Ok(env.access_at(snapshot))
    }

    fn nested(&self) -> crate::session::nested::NestedSql<'_> {
        crate::session::nested::NestedSql::new(
            self.session,
            self.ddl.storage().transaction(),
            self.run.control,
        )
        .with_settings(self.run.settings)
        .with_relations(&self.transitions)
        .with_snapshot(self.caller_snapshot)
    }

    fn check_locking_read(&self, node: &parser::Node) -> error::Result<()> {
        if self.caller_snapshot.is_some() && node.contains_query_lock() {
            use parser::query::LockClause::*;
            let tag = match node.as_query().and_then(|query| query.lock()) {
                Some(KeyShare | KeyShareNoWait | KeyShareSkipLocked) => "SELECT FOR KEY SHARE",
                Some(Share | ShareNoWait | ShareSkipLocked) => "SELECT FOR SHARE",
                Some(NoKeyUpdate | NoKeyUpdateNoWait | NoKeyUpdateSkipLocked) => "SELECT FOR NO KEY UPDATE",
                Some(Wait | NoWait | SkipLocked | Duration(_)) => "SELECT FOR UPDATE",
                None => "SELECT",
            };
            return Err(Diagnostic::error(SqlState::FEATURE_NOT_SUPPORTED,
                format!("{tag} is not allowed in a non-volatile function")).into());
        }
        Ok(())
    }

    fn prepare_read(
        &self,
        access: &Access<'_>,
        parsed: &crate::ParsedStatement<'_>,
        command: crate::Statement<'_>,
        args: &Arguments,
        purpose: spi::Purpose<'_>,
    ) -> error::Result<Option<ReadPlan>> {
        if let crate::Statement::Select {
            query,
            explain: Some(format),
        } = command
        {
            let (columns, rows) = self.nested()
                .explain(
                    query,
                    format,
                    (mode(args), &args.values),
                    self.pending.borrow_mut().as_deref_mut(),
                )
                .map_err(|err| parsed.locate(err))?;
            return ReadPlan::materialized(columns, rows).map(Some);
        }
        if let crate::Statement::Select { query, explain: None } = command {
            self.check_locking_read(query.node)?;
            if query.node.requires_cte_materialization() {
                self.invalidate_expressions();
                if query.node.materialized_with_clause().definitions().any(|d| d.query.as_query().is_none()) {
                    self.writable(&command)?;
                }
                let checks = RefCell::default();
                let (columns, rows) = self.nested().query(
                    query, (mode(args), &args.values), None, Some(&checks),
                ).map_err(|err| parsed.locate(err))?;
                if let Some(pending) = self.pending.borrow_mut().as_deref_mut() {
                    pending.append(checks.into_inner());
                }
                return ReadPlan::materialized(columns, rows).map(Some);
            }
        }
        spi::prepare(access, parsed, command, mode(args), purpose)
    }

    fn bind<'a>(
        &self,
        access: &Access<'_>,
        source: &'a [u8],
        bind: Bind<'_>,
        names: bool,
        positioned: bool,
        resolution: Option<&mut Resolution>,
    ) -> error::Result<(crate::ParsedStatement<'a>, Arguments, Option<String>, Vec<usize>)> {
        let settings = access
            .settings
            .map(|(_, s)| s)
            .unwrap_or(&self.session.settings);
        let mut parsed = parse(source, Session::compile_settings_for(settings))?;
        let mut args = Arguments::default();
        let mut cursor = None;
        let parameter_ids;
        match bind {
            Bind::Named(locals) => {
                use sql_types::query::NameConflict;
                let detail;
                let policy = match locals.conflict() {
                    NameConflict::Error(text) => {
                        detail = text.to_owned();
                        NameConflict::Error(&detail)
                    }
                    NameConflict::PreferColumn => NameConflict::PreferColumn,
                    NameConflict::PreferParameter => NameConflict::PreferParameter,
                };
                let mut resolution = resolution;
                if let Some(shape) = resolution.as_deref_mut() {
                    // Error text is diagnostic data, not part of name resolution.
                    shape.preference = Some(Resolution::policy(policy));
                }
                parsed.expand_record_stars(|name| {
                    if let Some(shape) = resolution.as_deref_mut() {
                        shape.expanded = true;
                    }
                    locals.record_fields(name)
                });
                parameter_ids = parsed.bind_external_parameters(policy, |path| {
                    let id = locals.resolve(path);
                    if let Some(shape) = resolution.as_deref_mut() {
                        shape.lookups.push(id);
                        if let Some(names) = &mut shape.names {
                            if let [name] = path {
                                names.push((*name).to_owned());
                            } else {
                                shape.names = None;
                            }
                        }
                    }
                    id
                })?;
                for &id in &parameter_ids {
                    let (ty, value) = locals.value(id)?;
                    if names {
                        args.names.push(locals.name(id)?);
                    }
                    args.types.push(Some(ty));
                    args.values.push(value);
                }
                if positioned {
                    if let Some(name) = parsed.take_current_of() {
                        cursor = Some(locals.current_of(&name)?.unwrap_or(name));
                    }
                }
            }
            Bind::Positional(values) => {
                parameter_ids = Vec::new();
                for (ty, value) in values {
                    if names {
                        let pos = args.values.len() + 1;
                        args.names.push((pos, format!("${pos}")));
                    }
                    args.types.push(Some(ty.clone()));
                    args.values.push(value.clone());
                }
                parsed.check_parameters(args.types.len())?;
                if positioned {
                    cursor = parsed.take_current_of();
                }
            }
        }
        Ok((parsed, args, cursor, parameter_ids))
    }
    fn check_worker_read(&self, access: &Access<'_>, plan: &ReadPlan) -> error::Result<()> {
        if self.session.worker.is_some() {
            if plan.locks_rows {
                return Err(Diagnostic::error(
                    SqlState::INVALID_TRANSACTION_STATE,
                    "cannot modify data in a parallel worker",
                )
                .into());
            }
            if access
                .bindings
                .borrow()
                .iter()
                .any(|b| b.table.is_temporary())
            {
                return Err(Diagnostic::error(
                    SqlState::INVALID_TRANSACTION_STATE,
                    "cannot access temporary tables during a parallel operation",
                )
                .into());
            }
        }
        Ok(())
    }

    fn writable(&self, command: &crate::Statement<'_>) -> error::Result<()> {
        if self.caller_snapshot.is_some() || self.session.in_parallel() {
            let tag = match command {
                crate::Statement::Write(write) => match write.node.kind() {
                    parser::NodeKind::Insert => "INSERT",
                    parser::NodeKind::Update => "UPDATE",
                    parser::NodeKind::Delete => "DELETE",
                    parser::NodeKind::Merge => "MERGE",
                    _ => "a write",
                },
                crate::Statement::Ddl(crate::DdlStatement::AlterTable { .. }) => "ALTER TABLE",
                crate::Statement::Ddl(crate::DdlStatement::CommentFunction(..) | crate::DdlStatement::CommentDomain(..)) => "COMMENT",
                _ => "a utility command",
            };
            if self.caller_snapshot.is_some() {
                return Err(Diagnostic::error(
                    SqlState::FEATURE_NOT_SUPPORTED,
                    format!("{tag} is not allowed in a non-volatile function"),
                )
                .into());
            }
            if self.ddl.storage().transaction().is_read_only() {
                return Err(Diagnostic::error(
                    SqlState::READ_ONLY_SQL_TRANSACTION,
                    format!("cannot execute {tag} in a read-only transaction"),
                )
                .into());
            }
            return Err(crate::diagnostic::parallel_write(tag));
        }
        if self.ddl.storage().transaction().is_read_only() {
            return Err(error::transaction::Failure::ReadOnly.into());
        }
        Ok(())
    }
}

impl Statements for Invocation<'_, '_> {
    fn prepare(
        &self,
        source: &[u8],
        bind: Bind<'_>,
        purpose: Purpose,
    ) -> error::Result<Box<dyn Plan + '_>> {
        let env = self.environment();
        let access = self.query_access(&env)?;
        let cursor = matches!(purpose, Purpose::Cursor { .. });
        let dynamic_for = matches!(purpose, Purpose::Cursor { positioned: false })
            && matches!(bind, Bind::Positional(_));
        let command = if cursor && matches!(bind, Bind::Positional(_)) {
            let mode = crate::statement::postgres_mode(self.session.compile_settings());
            match parser::single_command(source, mode, stack_bounds()) {
                Ok(Some(command)) => Some(command),
                Ok(None) => {
                    return Err(Diagnostic::error(
                        SqlState::INVALID_CURSOR_DEFINITION,
                        "cannot open multi-query plan as cursor",
                    )
                    .into())
                }
                Err(parser::ParseErrorKind::StackLimit) => {
                    return Err(Diagnostic::error(
                        SqlState::STATEMENT_TOO_COMPLEX,
                        "stack depth limit exceeded",
                    )
                    .into())
                }
                Err(_) => None,
            }
        } else {
            None
        };
        let (input, prefix) = command.map_or((source, 0), |(span, _)| {
            (
                &source[span.start..span.end],
                String::from_utf8_lossy(&source[..span.start])
                    .chars()
                    .count(),
            )
        });
        let context = |err| {
            if cursor {
                sql_context(shift_position(err, prefix), source)
            } else {
                err
            }
        };
        let mut bind = bind;
        let cache = self.routine.and_then(|routine| {
            // Reuse only in the outer statement's original settings and
            // role. Scoped routines, triggers and nested calls have no key.
            if !matches!(bind, Bind::Named(_))
                || !matches!(purpose, Purpose::Expression)
                || self.expression_epoch.get() != 0
                || input.len() > 4096
                || self.run.settings.borrow().is_some()
                || self.session.temporary.get().is_some()
                || self.session.worker.is_some()
            {
                return None;
            }
            Some((&self.session.scalar_plans, routine, access.snapshot.catalog_generation()?))
        });
        if let (Some((slot, routine, generation)), Bind::Named(locals)) = (cache, &mut bind) {
            // Release the cache borrow before callbacks into the language.
            if let Some(saved) = slot.find(env.settings(), generation, routine, input) {
                if let Some(initial) = saved.rebind(*locals)? {
                    return Ok(Box::new(ScalarExecution::bind(self, saved.plan.clone(), initial)));
                }
            }
        }
        let mut resolution = Resolution { names: Some(Vec::new()), ..Default::default() };
        let (parsed, args, _, mut ids) = self
            .bind(&access, input, bind, false, false, cache.map(|_| &mut resolution))
            .map_err(context)?;
        let cache = cache.filter(|_| !resolution.expanded && resolution.names.is_some());
        let mut constant = false;
        let mut reusable = false;
        let mut locator = None;
        let purpose = match purpose {
            Purpose::Query => spi::Purpose::Query,
            Purpose::Cursor { positioned } => {
                spi::Purpose::Cursor(positioned.then_some(&mut locator))
            }
            Purpose::Expression => spi::Purpose::Expression { constant: &mut constant, reusable: &mut reusable },
            Purpose::ResultSet => spi::Purpose::ResultSet,
        };
        let command_kind = parsed.classify().map_err(context)?;
        let plan = match command_kind {
            // A FOR loop can consume RETURNING rows, but OPEN still needs
            // a read plan. Finish the write before the first pull.
            crate::Statement::Write(write) if dynamic_for && write.node.has_returning() => {
                self.invalidate_expressions();
                self.writable(&command_kind)?;
                let mut checks = self.pending.borrow_mut();
                let pending = checks.as_deref_mut().ok_or_else(sql_error::unsupported)?;
                let (_, output) = self.nested()
                    .write(pending, write, (mode(&args), &args.values))
                    .map_err(context)?;
                let (columns, values) = output.ok_or_else(sql_error::invalid_row)?;
                Some(ReadPlan::materialized(columns, values)?)
            }
            _ => self.prepare_read(&access, &parsed, command_kind, &args, purpose).map_err(context)?,
        };
        let Some(plan) = plan else {
            let (_, command) = command.ok_or_else(sql_error::unsupported)?;
            let tag = String::from_utf8_lossy(command).to_ascii_uppercase();
            return Err(Diagnostic::error(
                SqlState::INVALID_CURSOR_DEFINITION,
                format!("cannot open {tag} query as cursor"),
            )
            .into());
        };
        self.check_worker_read(&access, &plan)?;
        let columns = columns(plan.columns()).map_err(context)?;
        let Access {
            bindings, snapshot, ..
        } = access;
        if reusable && bindings.borrow().is_empty() {
            if let Some(expression) = plan.prepare_expression(&args.types) {
                if ids.is_empty() {
                    ids.extend(0..args.types.len());
                }
                let plan = Arc::new(ScalarPlan { expression, ids, columns });
                if let Some((slot, routine, generation)) = cache {
                    slot.save(env.settings(), generation, routine, input, args.types, resolution, &plan);
                }
                return Ok(Box::new(ScalarExecution::bind(self, plan, args.values)));
            }
        }
        Ok(Box::new(Prepared {
            prefix,
            host: self,
            env,
            snapshot,
            bindings,
            locator,
            plan,
            columns,
            args,
            constant,
        }))
    }

    fn execute(
        &self,
        source: &[u8],
        bind: Bind<'_>,
        demand: Demand,
        names: bool,
    ) -> error::Result<Executed> {
        self.invalidate_expressions();
        let env = self.environment();
        let access = self.query_access(&env)?;
        let dynamic = matches!(bind, Bind::Positional(_));
        let capture = !matches!(demand, Demand::Discard);
        let point = !dynamic && self.routine.is_some() && self.session.worker.is_none()
            && self.session.temporary.get().is_none() && self.run.settings.borrow().is_none()
            && crate::PointRead::named_parameter(source);
        let mut resolution = Resolution::default();
        let (parsed, args, cursor, _) =
            self.bind(&access, source, bind, names, true, point.then_some(&mut resolution))
                .map_err(|error| {
                    if capture {
                        sql_context(error, source)
                    } else {
                        error
                    }
                })?;
        let mode = mode(&args);
        let command = parsed.classify()?;
        if let crate::Statement::Select { query, explain } = command {
            let nested = self.nested();
            let writable = self.pending.borrow().is_some();
            // EXPLAIN and materialized WITH already run as nested statements.
            // A worker executes against its assigned snapshot.
            let ordinary = explain.is_none() && !query.node.requires_cte_materialization();
            let key = match args.types.as_slice() {
                [Some(ty)] if ordinary && point && !resolution.expanded
                    && matches!(ty.oid(), Oid::INT2 | Oid::INT4 | Oid::INT8) => Some(ty),
                _ => None,
            };
            let execute = |access: &Access<'_>, checks: &mut DeferredChecks| {
                let compile = || if ordinary && dynamic && !capture {
                    self.check_locking_read(query.node)?;
                    spi::prepare_select(access, query, mode).map_err(|error| parsed.locate(error))
                } else {
                    self.prepare_read(
                        access, &parsed, crate::Statement::Select { query, explain }, &args, spi::Purpose::Query,
                    )
                    .and_then(|plan| plan.ok_or_else(sql_error::unsupported))
                    .map_err(|error| if capture { sql_context(error, source) } else { error })
                };
                let plan = (|| {
                    let Some((ty, generation)) = key.and_then(|ty| {
                        Some((ty, access.snapshot.catalog_generation()?))
                    }) else {
                        return compile().map(Arc::new);
                    };
                    let saved = self.point.take();
                    if let Some(entry) = saved.filter(|e| e.matches(query, generation, &resolution, ty)) {
                        if point_reads::rebind(access, &entry.table, &entry.plan)? {
                            let plan = entry.plan.clone();
                            self.point.replace(Some(entry));
                            return Ok(plan);
                        }
                    }
                    let plan = Arc::new(compile()?);
                    if let Some(table) = point_reads::parameter_table(access, &plan, ty)? {
                        self.point.replace(Some(Box::new(SavedPoint {
                            generation, source: query.source.into(), settings: query.settings,
                            resolution: resolution.clone(), table, plan: plan.clone(),
                        })));
                    }
                    Ok(plan)
                })();
                // A DDL lock wait can invalidate even a negative lookup. Retry
                // before pulling any rows, never after a side effect.
                if ordinary && self.session.worker.is_none() && nested.can_rebind() && access.needs_rebind(&plan)? {
                    return Err(error::transaction::Failure::StaleWrite.into());
                }
                let plan = plan?;
                self.check_worker_read(access, &plan)?;
                // Publish set_config changes only when this statement attempt succeeds.
                let run = spi::Run {
                    settings: access.statement_settings.unwrap_or(self.run.settings),
                    ..self.run
                };
                let rows = spi::read(
                    self.session, access, &plan, &args.values, demand,
                    writable.then_some(checks), run,
                )
                .map_err(|error| if capture { sql_context(error, source) } else { error })?;
                Ok((rows, if capture { columns(plan.columns())? } else { Vec::new() }))
            };
            let ((rows, columns), checks) = if ordinary && self.session.worker.is_none() {
                nested.statement(execute)?
            } else {
                let mut checks = DeferredChecks::default();
                (execute(&access, &mut checks)?, checks)
            };
            if let Some(pending) = self.pending.borrow_mut().as_deref_mut() {
                pending.append(checks);
            }
            return Ok(Executed {
                kind: CommandKind::Query,
                columns,
                row: rows.first,
                arguments: args,
                processed: rows.processed,
            });
        }
        if capture
            && !matches!(&command, crate::Statement::Write(write) if write.node.has_returning())
        {
            return Err(sql_error::unsupported());
        }
        self.writable(&command).map_err(|error| {
            if capture {
                sql_context(error, source)
            } else {
                error
            }
        })?;
        if let crate::Statement::Session(crate::SessionCommand::SetParameter(action)) = &command {
            let key = Session::session_key(action.as_text())?;
            use variables::Key;
            if matches!(key, Key::TransactionIsolation
                | Key::TransactionReadOnly)
            {
                return Err(sql_error::unsupported());
            }
            let value = self.session.parameter_input(key, action)?;
            let local = action.kind() == parser::NodeKind::SetLocalParameter;
            let mut pending = self.run.settings.borrow_mut();
            let settings = pending.get_or_insert_with(|| Box::new(env.settings().clone()));
            settings.assign(key, value, local, true);
            return Ok(Executed {
                kind: CommandKind::Utility, columns: Vec::new(), row: None,
                arguments: args, processed: 0,
            });
        }
        // Closing a portal needs no write queue. A volatile function may
        // be called from a read plan that has no deferred checks to publish.
        if let crate::Statement::Session(crate::SessionCommand::Cursor(node)) = &command {
            if let Some(parser::CursorCommand::Close(name)) = node.cursor_command() {
                self.session.close_cursor(name.unwrap_or_default())?;
                return Ok(Executed {
                    kind: CommandKind::Utility, columns: Vec::new(), row: None,
                    arguments: args, processed: 0,
                });
            }
        }
        let mut checks = self.pending.borrow_mut();
        let pending = checks.as_deref_mut().ok_or_else(sql_error::unsupported)?;
        if let crate::Statement::Write(write) = command {
            if !capture && !dynamic && write.node.has_returning() {
                return Err(Diagnostic::error(
                    SqlState::SYNTAX_ERROR,
                    "query has no destination for result data",
                )
                .into());
            }
            let positioned;
            let write = if let Some(name) = cursor {
                let returning = write.node.returning_projection();
                let mutation = returning.as_ref().map_or(write.node, |(node, _)| node);
                let target = binding::write_target(mutation)
                    .ok_or_else(sql_error::unsupported)?
                    .source;
                let table = access.table(crate::TableReference {
                    name: target.name.as_text(),
                    schema: target.schema.map(parser::Node::as_text),
                })?;
                let value = self.session.portals.positioned_row(&name, &table)?;
                let key = &table.codec().columns()[table.codec().primary_slot()];
                positioned = write
                    .node
                    .positioned_write(
                        std::str::from_utf8(&key.name)?,
                        value
                            .as_i64()
                            .map_err(physical_expr::Error::from)?
                            .ok_or_else(sql_error::invalid_row)?,
                    )
                    .ok_or_else(sql_error::unsupported)?;
                crate::WriteSource {
                    node: &positioned,
                    ..write
                }
            } else {
                write
            };
            let (count, output) =
                self.nested()
                    .write(pending, write, (mode, &args.values))
                    .map_err(|error| {
                        if dynamic || capture {
                            spi::locate_body(error, source, parser::Span::default())
                        } else {
                            parsed.locate(error)
                        }
                    })?;
            let output = output.unwrap_or_default();
            return Ok(Executed {
                kind: CommandKind::Write,
                columns: columns(&output.0)?,
                row: output.1.into_iter().next(),
                arguments: args,
                processed: count,
            });
        }
        let mut notices = self.notices.borrow_mut();
        let notices = &mut **notices;
        let processed = match command {
            crate::Statement::Session(crate::SessionCommand::Cursor(node)) => {
                let queue = RefCell::new(std::mem::take(pending));
                let mut settings = self.run.settings.take();
                let result = self.session.nested_cursor(
                    node, source, &access, self.run.control, Some(&queue), &mut settings,
                );
                *pending = queue.into_inner();
                self.run.settings.replace(settings);
                result.map_err(|error| parsed.locate(error))
            }
            crate::Statement::Session(crate::SessionCommand::SetConstraints {
                names,
                deferred,
            }) => {
                crate::session::nested::NestedSql::new(
                    self.session,
                    self.ddl.storage().transaction(),
                    self.run.control,
                )
                .with_settings(self.run.settings)
                .set_constraints(pending, &names, deferred)?;
                Ok(0)
            }
            crate::Statement::Ddl(crate::DdlStatement::Block(language, body, span)) => {
                self.session
                    .with_block_depth(|| {
                        self.session.run_inline(
                            self.ddl,
                            language,
                            body,
                            notices,
                            self.run.settings,
                            pending,
                        )
                    })
                    .map_err(|error| spi::locate_body(error, body, span))?;
                Ok(0)
            }
            crate::Statement::Ddl(command) => {
                let nested = self.nested();
                let mut settings = self.run.settings.take();
                // Publish utility notices before the next PL statement can emit its own.
                let mut emitted = Notices::default();
                let result = nested.utility(self.ddl, command, &mut emitted, &mut settings, pending);
                self.session.notices.borrow_mut().append(&mut emitted.0);
                self.run.settings.replace(settings);
                result.map_err(|error| parsed.locate(error))?;
                Ok(0)
            }
            _ => Err(sql_error::unsupported()),
        }?;
        Ok(Executed {
            kind: CommandKind::Utility,
            columns: Vec::new(),
            row: None,
            arguments: args,
            processed,
        })
    }
}
