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

use crate::rows::Access;
use crate::select::ScanParameters;
use variables::instance::{Configuration, Input, Change};
use variables::{Key, Isolation as ConfigIsolation, SessionSettings, Value as Setting};
use values::ScalarValue;
use std::cell::RefCell;
use std::time::Instant;
use std::{num::NonZeroUsize, sync::Arc};

use catalog::ClusterCatalog;
use binding::state::Parameters;
use sql_types::{SqlType, Oid};
use crate::{PointRead, RowStore};
use crate::{
    SavepointCommand, SessionCommand, Statement,
    TransactionAccess, TransactionCommand, TransactionIsolation, TransactionSetting,
    SessionValue, VariableAssignment, VariableProjection, VariableScope, VariableValue,
};
use engine::{Isolation, Transaction};

use crate::system_view;

mod ddl;
pub(crate) mod cursor;
mod point_reads;
pub(crate) mod prepared;
pub use prepared::PreparedStatement;
pub(crate) mod environment;
mod functions;
pub(crate) use functions::StoredCalls;
mod parallel;
mod portal;
mod spi;
use functions::AttemptSettings;
mod authorization;
mod nested;
pub(crate) mod trigger;
mod explain;
pub(crate) use write::{BoundRules, StatementProducts};
pub(crate) use explain::{ViewFilters, ViewInput, WriteSourcePlan};
pub(crate) use write::ViewJoinMetrics;
mod write;
mod copy;
pub use copy::{CopyOutput, CopyRequest, CopySummary};
#[cfg(test)]
mod tests;

use point_reads::PointReads;

/// Resolves symbolic PostgreSQL output using the statement's snapshot.
#[derive(Clone, Copy)]
pub struct ObjectNames<'a> {
    labels: Option<Labels<'a>>,
    binary_cursor: bool,
}

impl<'a> ObjectNames<'a> {
    fn new(labels: Option<Labels<'a>>) -> Self {
        Self { labels, binary_cursor: false }
    }

    /// A binary SQL cursor supplies the default for simple-query FETCH.
    pub fn binary_cursor(self) -> bool { self.binary_cursor }
}

#[derive(Default)]
struct SavedLabels {
    objects: std::collections::BTreeMap<(Oid, u32), String>,
    records: std::collections::BTreeMap<Oid, Vec<Oid>>,
}

#[derive(Clone, Copy)]
enum Labels<'a> {
    Live(&'a Session, &'a Access<'a>),
    Saved(&'a SavedLabels),
}

// Array metadata preserves a domain's OID. Its fields, if any, belong
// to the underlying composite, while the cached key stays the declared OID.
fn record_output_types(access: &Access<'_>, oid: Oid) -> error::Result<Vec<Oid>> {
    let resolver = access.resolver()?;
    let base = if let Some(domain) = resolver.domain_type(oid)? {
        if !domain.base_type().is_composite() { return Ok(Vec::new()); }
        domain.base_type().oid()
    } else {
        oid
    };
    Ok(resolver.composite_fields(base)?.iter().map(|(_, ty)| ty.base_type().oid()).collect())
}

impl ObjectNames<'_> {
    /// Materialized RETURNING results may be encoded after their statement
    /// snapshot closes. Use the same tuple descriptor as the execution.
    pub fn record_types(self, ty: &SqlType) -> error::Result<Vec<Oid>> {
        if let Some(fields) = ty.record_fields() {
            return Ok(fields.iter().map(|(_, ty)| ty.base_type().oid()).collect());
        }
        if !ty.is_composite() { return Ok(Vec::new()); }
        match self.labels {
            Some(Labels::Live(_, access)) => record_output_types(access, ty.oid()),
            Some(Labels::Saved(saved)) => Ok(saved.records.get(&ty.oid()).cloned().unwrap_or_default()),
            None => Ok(Vec::new()),
        }
    }

    fn output_function(self, ty: &SqlType) -> error::Result<Option<catalog::TypeIo>> {
        if ty.native_size().is_none() { return Ok(None); }
        let Some(Labels::Live(_, access)) = self.labels else { return Err(sql_error::unsupported()) };
        Ok(access.resolver()?.type_io(ty, false)?)
    }

    fn render_native(self, routine: &catalog::TypeIo, bytes: &[u8]) -> error::Result<Vec<u8>> {
        let Some(Labels::Live(session, access)) = self.labels else { return Err(sql_error::unsupported()) };
        session.type_io(access.owner, routine, Some(bytes))
    }

    pub fn native_text(self, ty: &SqlType, bytes: &[u8]) -> error::Result<String> {
        let io = self.output_function(ty)?.ok_or_else(sql_error::invalid_row)?;
        String::from_utf8(self.render_native(&io, bytes)?).map_err(|_| sql_error::invalid_row())
    }

    pub fn label(self, kind: Oid, id: u32) -> error::Result<String> {
        // Materialized RETURNING rows can outlive the statement snapshot.
        // Built-in type names do not require a catalog lookup.
        if kind == Oid::REGTYPE && self.labels.is_none() {
            if let Some(ty) = Oid(id).as_builtin() {
                return Ok(ty.display_name().into());
            }
        }
        match self.labels.ok_or_else(sql_error::invalid_row)? {
            Labels::Live(_, access) => Ok(access.resolver()?.object_name(kind, catalog::Oid(id))?),
            Labels::Saved(map) => map.objects.get(&(kind, id)).cloned().ok_or_else(sql_error::invalid_row),
        }
    }
}

pub enum Reply {
    Empty,
    Copy(Box<CopyRequest>),
    Deallocate(String),
    DeallocateAll(Vec<String>),
    DiscardAll(Vec<String>),
    Plan(QueryRows),
    Command(&'static str, Option<u64>),
    Rows,
}

// Bound the input and output rows held before the next socket write.
// Large or unknown payloads and ordered diagnostics stay row-at-a-time.
fn output_batch_size(plan: &ReadPlan, access: &Access<'_>) -> error::Result<NonZeroUsize> {
    const MAX_ROWS: usize = 1024;
    const MEMORY_BUDGET: usize = 64 * 1024;
    let Some(table) = plan.streaming_scan().filter(|table| !table.is_virtual()) else {
        return Ok(NonZeroUsize::MIN);
    };
    let relation = access.resolve(table)?;
    let layout = relation.codec().layout();
    let mut row_bytes = 2 * size_of::<Vec<ScalarValue>>();
    for column in layout
        .columns()
        .iter()
        .chain(plan.columns().iter().map(|c| &c.descriptor))
    {
        let declaration = &column.sql_type;
        row_bytes = row_bytes.saturating_add(size_of::<ScalarValue>());
        if declaration.is_text() || declaration.is_binary_string() {
            let Some(payload) = declaration.max_bytes() else {
                return Ok(NonZeroUsize::MIN);
            };
            row_bytes = row_bytes.saturating_add(payload as usize);
        } else if declaration.is_decimal() {
            return Ok(NonZeroUsize::MIN);
        }
    }
    Ok(NonZeroUsize::new((MEMORY_BUDGET / row_bytes).min(MAX_ROWS)).unwrap_or(NonZeroUsize::MIN))
}

pub(crate) type QueryRows = (Vec<crate::SelectColumn>, Vec<Vec<ScalarValue>>);

/// Ordinary prepared statements rebind under current relation locks on
/// every execution. Only parameter and result types survive across DDL.
/// Literal and generic point plans rebind by OID and catalog revision.
#[derive(Clone)]
pub struct PreparedMetadata {
    pub parameters: Vec<Option<SqlType>>,
    pub columns: Vec<crate::SelectColumn>,
    usage: Arc<prepared::PlanUsage>,
}

impl PreparedMetadata {
    pub fn new(parameters: Vec<Option<SqlType>>, columns: Vec<crate::SelectColumn>) -> Self {
        Self { parameters, columns, usage: Arc::default() }
    }
}

pub(crate) fn parse(source: &[u8], settings: crate::CompileSettings) -> error::Result<crate::ParsedStatement<'_>> {
    crate::statement::parse_postgres(
        source,
        crate::StackBounds { low: 0, high: usize::MAX },
        settings,
    ).map_err(error::Error::from)
}

type ReadPlan = crate::CompiledQuery<crate::rows::BindingId, catalog::Oid>;

enum ReadExecution {
    Ordinary(ReadPlan, Vec<ScalarValue>),
    Prepared(ReadPlan, Vec<ScalarValue>, prepared::PlanChoice),
    Point(Arc<ReadPlan>, ScalarValue),
}

impl ReadExecution {
    fn parts(&self) -> (&ReadPlan, &[ScalarValue]) {
        match self {
            Self::Ordinary(plan, values) | Self::Prepared(plan, values, _) => (plan, values),
            Self::Point(plan, value) => (plan, std::slice::from_ref(value)),
        }
    }
}

fn execution_parameters<'a>(
    prepared: Option<(&'a PreparedMetadata, &'a [ScalarValue])>,
) -> (Parameters<'a>, &'a [ScalarValue]) {
    match prepared {
        Some((metadata, values)) => (Parameters::Prepared(&metadata.parameters), values),
        None => (Parameters::Simple, &[]),
    }
}

fn compile_read(access: &Access<'_>, query: crate::QuerySource<'_>, parameters: Parameters<'_>)
    -> error::Result<ReadPlan>
{
    plan_read(access, query, parameters, ScanParameters::Execute(&[]))
}

fn plan_read(
    access: &Access<'_>, query: crate::QuerySource<'_>, parameters: Parameters<'_>, scans: ScanParameters<'_>,
) -> error::Result<ReadPlan> {
    crate::prepare_select(access.resolver()?, b"", query, parameters, scans, || Ok(access))
}

fn compile_write(access: &Access<'_>, source: crate::WriteSource<'_>, parameters: Parameters<'_>)
    -> error::Result<crate::CompiledWrite<crate::rows::BindingId>>
{
    crate::prepare_write(access.resolver()?, source, parameters, |table, kind| access.write_target(table, kind, None))
}

pub struct Notice {
    pub severity: &'static str,
    pub state: sql_error::SqlState,
    pub message: String,
    pub detail: Option<String>,
    pub context: Option<String>,
    pub position: Option<usize>,
}

impl Notice {
    fn new(severity: &'static str, state: sql_error::SqlState, message: String) -> Self {
        Self { severity, state, message, detail: None, context: None, position: None }
    }
}

struct RoutineLocation {
    language: &'static dyn sql_spi::Language,
    signature: String,
    line: usize,
    label: &'static str,
}

impl From<sql_error::Diagnostic> for Notice {
    fn from(d: sql_error::Diagnostic) -> Self {
        Self { severity: d.severity.as_str(), state: d.state, message: d.message,
            detail: d.detail, context: d.context, position: d.position }
    }
}

pub struct Session {
    pub(crate) memory: executor::MemoryBudget,
    worker: Option<parallel::Worker>,
    leader: std::cell::Cell<bool>,
    portals: portal::Portals,
    sql_source_depth: std::cell::Cell<usize>,
    routine_stack: RefCell<Vec<RoutineLocation>>,
    state: sql_session::SessionState,
    instance: RowStore,
    disconnected: Arc<dyn Fn() -> bool + Send + Sync>,
    client_id: u32,
    holds_advisory_locks: std::cell::Cell<bool>,
    backend_activity: Option<Arc<crate::system_view::BackendActivity>>,
    config: Arc<dyn Configuration>,
    active: Option<Transaction>,
    pub(crate) commands: RefCell<crate::rows::commands::HeapCommands>,
    deferred: crate::rows::DeferredChecks,
    sequences: std::cell::RefCell<catalog::SequenceSession>,
    large_objects: RefCell<functions::Descriptors>,
    transaction_timestamp: i64,
    // A READ COMMITTED query need not leave an engine snapshot behind.
    mode_fixed: bool,
    settings: SessionSettings,
    next: TransactionOverrides,
    failed_mode: Option<TransactionOverrides>,
    implicit_block: bool,
    temporary: std::sync::OnceLock<catalog::TemporaryNamespace>,
    local_buffers: std::sync::OnceLock<u64>,
    delete_rows: Vec<catalog::Oid>,
    point_reads: PointReads,
    statements: prepared::Statements,
    notices: std::cell::RefCell<Vec<Notice>>,
    block_depth: std::cell::Cell<usize>,
    security_restricted: std::cell::Cell<bool>,
    trigger_depth: std::cell::Cell<i32>,
    trigger_conditions: trigger::Conditions,
    native_host: Option<Arc<dyn trigger::native::INativeTriggerHost>>,
    execution_roles: authorization::ExecutionRoles,
    pub(crate) activity: nested::RelationActivity,
    rewriting: RefCell<Vec<(Oid, catalog::TriggerEvent)>>,
    nested_command: std::cell::Cell<u64>,
}

#[derive(Clone, Copy, Default)]
struct TransactionOverrides {
    deferrable: Option<bool>,
    isolation: Option<Isolation>,
    read_only: Option<bool>,
}

impl RowStore {
    pub fn database_exists(&self, database: &str) -> error::Result<bool> {
        let snapshot = self.engine().snapshot(None)?;
        Ok(ClusterCatalog.database_exists(&snapshot, database)?)
    }
}

impl SavepointCommand<'_> {
    fn outside_transaction(self) -> error::Error {
        let command = match self {
            Self::Create(_) => "SAVEPOINT",
            Self::Release(_) => "RELEASE SAVEPOINT",
            Self::Rollback(_) => "ROLLBACK TO SAVEPOINT",
        };
        sql_error::Diagnostic::error(sql_error::SqlState::NO_ACTIVE_SQL_TRANSACTION,
            format!("{command} can only be used in transaction blocks")).into()
    }

    fn missing(self) -> error::Error {
        let (Self::Create(name) | Self::Release(name) | Self::Rollback(name)) = self;
        sql_error::Diagnostic::error(sql_error::SqlState::INVALID_SAVEPOINT_SPECIFICATION,
            format!(r#"savepoint "{}" does not exist"#, String::from_utf8_lossy(name))).into()
    }
}

fn snapshot_name(owner: u64, ordinal: usize) -> String {
    format!("{:08X}-{:08X}-{ordinal}", owner >> 32, owner as u32)
}

fn snapshot_key(name: &str) -> Option<(u64, usize)> {
    let (high, rest) = name.split_once('-')?;
    let (low, ordinal) = rest.split_once('-')?;
    let owner = (u32::from_str_radix(high, 16).ok()? as u64) << 32 | u32::from_str_radix(low, 16).ok()? as u64;
    let ordinal = ordinal.parse().ok()?;
    (snapshot_name(owner, ordinal) == name).then_some((owner, ordinal))
}

fn chain_outside_transaction(commit: bool) -> error::Error {
    let command = if commit { "COMMIT" } else { "ROLLBACK" };
    sql_error::Diagnostic::error(sql_error::SqlState::NO_ACTIVE_SQL_TRANSACTION,
        format!("{command} AND CHAIN can only be used in transaction blocks")).into()
}

fn check_transaction_exit(statement: &Statement<'_>) -> error::Result<()> {
    match statement {
        Statement::Transaction(TransactionCommand::PrepareTransaction | TransactionCommand::Commit | TransactionCommand::Rollback | TransactionCommand::Chain { .. })
        | Statement::Session(SessionCommand::Savepoint(SavepointCommand::Rollback(_))) => Ok(()),
        _ => Err(sql_error::Diagnostic::error(
            sql_error::SqlState::IN_FAILED_SQL_TRANSACTION,
            "current transaction is aborted, commands ignored until end of transaction block",
        ).into()),
    }
}

impl Session {
    pub fn new(
        instance: RowStore,
        config: Arc<dyn Configuration>,
        disconnected: impl Fn() -> bool + Send + Sync + 'static,
        client_id: u32,
    ) -> Self {
        let snapshot = config.snapshot();
        Self {
            memory: executor::MemoryBudget::default(),
            instance,
            disconnected: Arc::new(disconnected),
            client_id,
            state: sql_session::SessionState::new(client_id),
            holds_advisory_locks: Default::default(),
            backend_activity: Default::default(),
            config,
            active: None,
            commands: Default::default(),
            deferred: Default::default(),
            sequences: Default::default(),
            large_objects: Default::default(),
            transaction_timestamp: 0,
            mode_fixed: false,
            settings: SessionSettings::inherit(snapshot),
            next: TransactionOverrides::default(),
            failed_mode: None,
            implicit_block: false,
            temporary: Default::default(),
            local_buffers: Default::default(),
            delete_rows: Vec::new(),
            point_reads: PointReads::default(),
            statements: Default::default(),
            notices: Default::default(),
            worker: None,
            leader: Default::default(),
            portals: Default::default(),
            sql_source_depth: Default::default(),
            routine_stack: Default::default(),
            block_depth: Default::default(),
            security_restricted: Default::default(),
            trigger_depth: Default::default(),
            trigger_conditions: Default::default(),
            native_host: None,
            execution_roles: Default::default(),
            activity: Default::default(),
            rewriting: Default::default(),
            nested_command: Default::default(),
        }
    }

    pub fn register_backend(&mut self, pid: i32) {
        // Startup can open the database before pgwire assigns its backend PID.
        // Never publish the temporary session ID as a backend.
        self.client_id = pid as u32;
        self.state.register_backend(pid as u32, "");
        self.backend_activity = Some(Arc::default());
        self.publish_backend();
    }

    fn publish_backend(&self) {
        if let (Some(connection), Some(active)) = (&self.instance.connection, &self.backend_activity) {
            self.instance.backends.register(
                self.client_id as i32, connection, self.settings.session_user(), active.clone(),
            );
        }
    }

    pub fn startup_parameter(&mut self, name: &str, text: &str) -> error::Result<()> {
        let key = Self::session_key(name.as_bytes())?;
        self.check_parameter_access(key)?;
        let value = Self::parse_parameter(&self.settings, key, text)?;
        self.settings.apply_default(variables::Source::Client, key, value);
        Ok(())
    }

    /// Failure to report a changed setting is a warning. The SET itself
    /// has already succeeded and must not be rolled back.
    pub fn encode_parameter(&self, name: &str, value: &str) -> Result<Vec<u8>, Notice> {
        use sql_types::postgres::Encoding;
        let Some(Setting::Text(client)) = self.settings.get(Key::ClientEncoding) else { unreachable!() };
        let encoding = Encoding::parse(client).expect("validated client encoding");
        sql_function::conversion::encode_text(encoding, value).map_err(|_| {
            let mut warning = Notice::new(
                "WARNING", sql_error::SqlState::UNTRANSLATABLE_CHARACTER,
                format!(r#"could not report value of parameter "{name}" to the client"#),
            );
            warning.detail = Some(format!(r#"The value cannot be converted to client encoding "{client}"."#));
            warning
        })
    }

    pub fn parameter_changes(&mut self) -> Vec<(&'static str, String)> {
        self.settings.take_reports()
    }

    pub fn start(&mut self, database: Option<&str>) -> error::Result<()> {
        if self.instance.connection.is_none() {
            let name = database.unwrap_or(catalog::DEFAULT_DATABASE);
            let connection = self.instance.directory.connect(self.instance.engine().as_ref(), name)?;
            let engine = self.instance.engine();
            let defaults = connection.catalog().login_defaults(&engine.snapshot(None)?, "root")?;
            for (source, values) in [
                (variables::Source::Global, defaults.global),
                (variables::Source::Database, defaults.database),
                (variables::Source::Role, defaults.role),
                (variables::Source::DatabaseRole, defaults.database_role),
            ] {
                for (name, text) in values {
                    let key = Self::session_key(name.as_bytes())?;
                    let value = key.parse(&text).map_err(crate::diagnostic::configuration)?;
                    self.settings.apply_default(source, key, value);
                }
            }
            let database = connection.catalog().database_oid().0;
            self.instance.engine = Arc::new(self.instance.engine.bind(database));
            self.instance.connection = Some(Arc::new(connection));
            self.publish_backend();
        }
        Ok(())
    }

    pub fn statement_clock(&self) -> crate::StatementClock {
        let Some(Setting::TimeZone(zone)) = self.settings.get(Key::TimeZone) else { unreachable!() };
        crate::StatementClock(zone.clone())
    }

    pub fn extra_float_digits(&self) -> i8 {
        let Some(Setting::Signed(n)) = self.settings.get(Key::ExtraFloatDigits) else { unreachable!() };
        *n as i8
    }

    pub fn bytea_output(&self) -> &str {
        let Some(Setting::Text(style)) = self.settings.get(Key::ByteaOutput) else { unreachable!() };
        style
    }

    pub fn interval_style(&self) -> &str {
        let Some(Setting::Text(style)) = self.settings.get(Key::IntervalStyle) else { unreachable!() };
        style
    }

    pub fn date_style(&self) -> &str {
        let Some(Setting::Text(style)) = self.settings.get(Key::DateStyle) else { unreachable!() };
        style
    }

    fn compile_settings(&self) -> crate::CompileSettings {
        Self::compile_settings_for(&self.settings)
    }

    fn compile_settings_for(current: &SessionSettings) -> crate::CompileSettings {
        let Some(Setting::Text(style)) = current.get(Key::DateStyle) else { unreachable!() };
        let mut settings = crate::CompileSettings::default();
        settings.index_scan = current.boolean(Key::EnableIndexscan);
        settings.index_only_scan = current.boolean(Key::EnableIndexonlyscan);
        settings.bitmap_scan = current.boolean(Key::EnableBitmapscan);
        settings.sequential_scan = current.boolean(Key::EnableSeqscan);
        let limit = |key| {
            let Some(Setting::Integer(n)) = current.get(key) else { unreachable!() };
            *n as usize
        };
        settings.collapse.from = limit(Key::FromCollapseLimit);
        settings.collapse.join = limit(Key::JoinCollapseLimit);
        settings.collapse.geqo_threshold = current.boolean(Key::Geqo).then(|| limit(Key::GeqoThreshold));
        settings.joins = codegen::JoinMethods {
            partitionwise: current.boolean(Key::EnablePartitionwiseJoin),
            nested_loop: current.boolean(Key::EnableNestloop),
            hash: current.boolean(Key::EnableHashjoin),
            merge: current.boolean(Key::EnableMergejoin),
        };
        // The only parallel scan implemented today uses two worker ranges.
        settings.parallel_scan = matches!(current.get(Key::MaxParallelWorkersPerGather),
            Some(Setting::Integer(workers)) if *workers >= 2);
        settings.sql_mode = settings.sql_mode.with_pipes_as_concat();
        if let Some(Setting::Collation(rule)) = current.get(Key::CollationConnection) {
            settings.connection_collation = *rule;
        }
        settings.date_order = crate::temporal::DateOrder::from_style(style);
        settings.has_zone_history = matches!(current.get(Key::TimeZone),
            Some(Setting::TimeZone(variables::TimeZone::Named { .. })));
        if current.boolean(Key::StandardStrings) {
            settings.sql_mode = settings.sql_mode.with_standard_strings();
        }
        settings
    }

    /// Undo failed work before the frontend receives the error. The wire
    /// transaction stays failed until COMMIT, ROLLBACK or ROLLBACK TO.
    pub fn abort_failed_scope(&mut self) -> error::Result<()> {
        if let Some(tx) = self.active.as_ref() {
            if let Some(name) = self.settings.last_savepoint() {
                if self.instance.engine().rollback_to_named(tx, name).is_ok() {
                    self.activity.cursors.get_mut().rollback_to(name);
                    self.commands.get_mut().rollback_to(name);
                    self.portals.restore(name, true);
                self.deferred.rollback_to(name, &self.activity.constraints);
                    self.settings.restore_savepoint();
                    return Ok(());
                }
            }
            self.failed_mode = Some(self.transaction_mode(tx));
            return self.transaction(TransactionCommand::Rollback);
        }
        self.settings.finish(false);
        Ok(())
    }

    /// Parse and Bind must reject ordinary statements before Execute in a
    /// failed transaction. Use the same classification as simple queries.
    pub fn check_transaction_exit(&self, sql: &[u8], allow_empty: bool) -> error::Result<()> {
        let parsed = parse(sql, self.compile_settings())?;
        if parsed.is_empty() {
            // Parse and Describe can inspect an empty statement after an
            // error. Binding it still requires a usable transaction.
            if allow_empty { return Ok(()); }
            return Err(sql_error::Diagnostic::error(
                sql_error::SqlState::IN_FAILED_SQL_TRANSACTION,
                "current transaction is aborted, commands ignored until end of transaction block",
            ).into());
        }
        check_transaction_exit(&parsed.classify()?)
    }

    pub fn ended_transaction(&self, sql: &[u8]) -> bool {
        self.active.is_none() && parse(sql, self.compile_settings()).is_ok_and(|statement| {
            matches!(statement.classify(),
                Ok(Statement::Transaction(TransactionCommand::PrepareTransaction | TransactionCommand::Commit | TransactionCommand::Rollback | TransactionCommand::Chain { .. })))
        })
    }

    /// Classify a recovery command before the wire library snapshots
    /// transaction status. A failed subtransaction still owns its parent.
    pub fn resumes_transaction(&mut self, sql: &[u8]) -> bool {
        let Ok(parsed) = parse(sql, self.compile_settings()) else { return false };
        match parsed.classify() {
            Ok(Statement::Session(SessionCommand::Savepoint(SavepointCommand::Rollback(_)))) =>
                self.active.is_some(),
            Ok(Statement::Transaction(TransactionCommand::Chain { .. })) => {
                if let Some(tx) = &self.active {
                    self.failed_mode = Some(self.transaction_mode(tx));
                }
                true
            }
            _ => false,
        }
    }

    fn reset_wait_limits(&mut self) {
        self.trigger_conditions = Default::default();
        self.execution_roles.reset();
        if self.active.is_some() {
            let statement = self.timeout(Key::QueryTimeout);
            let lock = self.timeout(Key::TransactionLockTimeout);
            self.active.as_mut().unwrap().set_wait_limits(statement, lock);
        }
    }

    /// PostgreSQL parses an entire simple query before executing any of it.
    /// Leave the single-statement path (including cached point reads) untouched.
    pub fn simple_batch<'q>(&self, sql: &'q str) -> error::Result<Option<Vec<&'q str>>> {
        let settings = self.compile_settings();
        let parts = parser::split_sql(
            sql.as_bytes(),
            crate::statement::postgres_mode(settings),
            false,
            parser::StackBounds { low: 0, high: usize::MAX },
        );
        if parts.ends.len() < 2 {
            return Ok(None);
        }
        let mut statements = Vec::with_capacity(parts.ends.len());
        let mut start = 0;
        for end in parts.ends {
            let text = sql.get(start..end).ok_or_else(sql_error::unsupported)?;
            let parsed = crate::statement::parse_postgres(
                text.as_bytes(), crate::StackBounds { low: 0, high: usize::MAX }, settings,
            ).map_err(|mut error| {
                // Syntax positions refer to the complete Query message. Only
                // count the preceding UTF-8 characters on the error path.
                if let Some(position) = &mut error.position {
                    *position += sql[..start].chars().count();
                }
                error::Error::from(error)
            })?;
            start = end;
            if !parsed.is_empty() {
                statements.push(text);
            }
        }
        Ok(Some(statements))
    }

    /// The frontend remains idle during the implicit block. BEGIN promotes
    /// it to an explicit transaction, and COMMIT or ROLLBACK ends either kind.
    pub fn start_simple_statement(&mut self, sql: &str, implicit: bool) -> error::Result<()> {
        let parsed = parse(sql.as_bytes(), self.compile_settings())?;
        match parsed.classify().map_err(|e| parsed.locate(e))? {
            Statement::Session(SessionCommand::Savepoint(point)) if implicit => {
                return Err(point.outside_transaction());
            }
            Statement::Transaction(TransactionCommand::Chain { commit }) if implicit =>
                return Err(chain_outside_transaction(commit)),
            Statement::Transaction(_) => return Ok(()),
            _ => {}
        }
        if implicit && self.active.is_none() {
            self.set_transaction_timestamp()?;
            self.begin()?;
            self.implicit_block = true;
        }
        Ok(())
    }

    pub fn finish_simple_block(&mut self, commit: bool) -> error::Result<()> {
        self.transaction(if commit { TransactionCommand::Commit } else { TransactionCommand::Rollback })
    }

    fn set_transaction_timestamp(&mut self) -> error::Result<()> {
        self.transaction_timestamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?.as_micros().try_into()?;
        Ok(())
    }

    pub fn describe_prepared(
        &mut self, source: &[u8], supplied: &[Option<SqlType>],
    ) -> error::Result<Option<PreparedMetadata>> {
        self.reset_wait_limits();
        let parsed = parse(source, self.compile_settings())?;
        if parsed.is_empty() {
            return Ok(None);
        }
        let count = usize::from(parsed.parameter_count().map_err(|error| match error {
            crate::PrepareError::Unsupported => sql_error::unsupported(),
            crate::PrepareError::TooManyParameters => sql_error::Diagnostic::error(sql_error::SqlState::PROGRAM_LIMIT_EXCEEDED, "too many statement parameters").into(),
        })?);
        let mut statement = parsed.classify().map_err(|error| parsed.locate(error))?;
        let hints = Parameters::Prepared(supplied);
        let rewritten;
        if let Statement::Select { query, .. } = &mut statement {
            rewritten = self.read_cte_policy(*query, hints).map_err(|e| parsed.locate(e))?;
            if let Some(node) = &rewritten { query.node = node; }
        }
        let (mut parameters, columns) = match statement {
            Statement::Session(SessionCommand::Cursor(node)) if count == 0 => {
                let columns = match node.cursor_command() {
                    Some(parser::CursorCommand::Fetch { name, is_move: false, .. }) => {
                        if self.portals.contains(name) {
                            self.portals.columns(name)?
                        } else {
                            self.activity.cursors.borrow().columns(name)?
                        }
                    }
                    _ => Vec::new(),
                };
                (Vec::new(), columns)
            }
            Statement::Session(SessionCommand::ShowParameter(name)) => {
                (Vec::new(), self.show_parameter(name)?.0)
            }
            Statement::Session(SessionCommand::ReadVariables { projections, has_row }) if count == 0 => {
                let (columns, _) = self.read_variables(projections, has_row.ok_or_else(sql_error::unsupported)?)?;
                (Vec::new(), columns)
            }
            Statement::Session(SessionCommand::ShowVariables { scope, like }) if count == 0 => {
                let (columns, _) = self.show_variables(scope, like)?;
                (Vec::new(), columns)
            }
            Statement::Ddl(crate::DdlStatement::CreateAs { explain: Some(options), .. }) if count == 0 => {
                (Vec::new(), explain::plan_columns(options))
            }
            Statement::Session(SessionCommand::Execute { name, args, explain: None }) if count == 0 => {
                let statement = self.require_statement(name, args.len())?;
                (Vec::new(), statement.metadata.columns.clone())
            }
            Statement::Session(SessionCommand::Execute { explain: Some(options), .. }) if count == 0 => {
                (Vec::new(), explain::plan_columns(options))
            }
            Statement::Copy(_) | Statement::CopyQuery(..) | Statement::Transaction(_) | Statement::Ddl(_) | Statement::Session(_) if count == 0 => {
                (Vec::new(), Vec::new())
            }
            Statement::Select { query, explain: Some(parser::query::ExplainFormat::Postgres(options)) } => {
                let inputs = if query.node.requires_cte_materialization() {
                    self.describe_writable_query(query, hints, count)?.0
                } else if let Some(node) = query.node.merge_read() {
                    plan_read(&self.read_access()?, crate::QuerySource { node, ..query }, hints, ScanParameters::Describe)?.parameter_types(count)
                } else if query.node.as_query().is_none() {
                    write::WritePlan::compile(&self.read_access()?, crate::WriteSource {
                        node: query.node, source: query.source, settings: query.settings,
                    }, hints)?.parameter_types(count)
                } else {
                    plan_read(&self.read_access()?, query, hints, ScanParameters::Describe)
                        .map_err(|err| parsed.locate(err))?.parameter_types(count)
                };
                (inputs, explain::plan_columns(options))
            }
            Statement::Select { query, explain: None } if query.node.requires_cte_materialization() => {
                self.describe_writable_query(query, hints, count).map_err(|err| parsed.locate(err))?
            }
            Statement::Select { query, explain: None } => {
                let plan = plan_read(&self.read_access()?, query, hints, ScanParameters::Describe)
                    .map_err(|err| parsed.locate(err))?;
                (plan.parameter_types(count), plan.columns().to_vec())
            }
            Statement::Write(write) if let Some(node) = write.node.merge_read() => {
                let query = crate::QuerySource { node, source: write.source, settings: write.settings };
                let plan = plan_read(&self.read_access()?, query, hints, ScanParameters::Describe)?;
                (plan.parameter_types(count), Vec::new())
            }
            Statement::Write(write) if write.node.requires_cte_materialization() => {
                self.describe_writable_query(write.into(), hints, count).map_err(|err| parsed.locate(err))?
            }
            Statement::Write(write) => {
                let access = self.read_access()?;
                let plan = write::WritePlan::compile(&access, write, hints)
                    .map_err(|err| parsed.locate(err))?;
                (plan.parameter_types(count), plan.columns().to_vec())
            }
            _ => return Err(sql_error::unsupported()),
        };
        for (slot, hint) in parameters.iter_mut().zip(supplied) {
            if hint.is_some() {
                slot.clone_from(hint);
            }
        }
        Ok(Some(PreparedMetadata::new(parameters, columns)))
    }

    /// Replaying a statement on the same committed view cannot resolve a
    /// stale tuple or schema. A retired tablet can otherwise cause an
    /// unbounded retry, including repeated calls to user functions.
    fn can_refresh_snapshot(&self, version: Option<u64>) -> error::Result<bool> {
        let Some(version) = version else { return Ok(false) };
        Ok(self.instance.engine().snapshot(None)?.version() > version)
    }

    fn read_access(&self) -> error::Result<Access<'_>> {
        self.access_for(self.active.as_ref(), None)
    }

    fn access_for<'a>(
        &'a self,
        owner: Option<&'a Transaction>,
        statement: Option<&'a engine::Statement>,
    ) -> error::Result<Access<'a>> {
        let engine = self.instance.engine();
        let snapshot = match statement {
            Some(statement) => engine.statement_snapshot(statement)?,
            None => engine.snapshot(owner)?,
        };
        Ok(Access {
            memory: &self.memory,
            statement,
            prepared: Some(&self.statements),
            cursors: Some(crate::session::cursor::View { sql: &self.activity.cursors, procedural: &self.portals }),
            commands: Some(&self.commands),
            settings: Some((self.config.as_ref(), self.execution_settings())),
            path: self.search_path(),
            statement_settings: None,
            bindings: Default::default(),
            common: &[], transition_tables: &[],
            instance: &self.instance,
            owner,
            reads: None,
            snapshot,
        })
    }

    fn function_notice(&self, message: String) {
        self.notices.borrow_mut().push(Notice::new("NOTICE", sql_error::SqlState::SUCCESSFUL_COMPLETION, message));
    }

    pub fn log_backend_message(&self, severity: &str) -> bool {
        self.settings.log_backend_message(severity)
    }

    pub fn drain_notices(&mut self) -> impl Iterator<Item = Notice> + '_ {
        self.take_notices(..)
    }

    fn take_notices(&mut self, range: impl std::ops::RangeBounds<usize>) -> impl Iterator<Item = Notice> + '_ {
        let minimum = match self.settings.get(Key::ClientMinMessages) {
            Some(Setting::Text(level)) => level.as_ref(),
            _ => "notice",
        };
        let settings = &self.settings;
        self.notices.get_mut().drain(range).inspect(move |notice| {
            if settings.log_backend_message(notice.severity) {
                let sqlstate = notice.state.code();
                let severity = notice.severity;
                if severity == "WARNING" {
                    tracing::warn!(sqlstate, severity, "SQL diagnostic");
                } else {
                    tracing::info!(sqlstate, severity, "SQL diagnostic");
                }
            }
        }).filter(move |Notice { severity, .. }| *severity == "INFO" || match minimum {
            "error" => false,
            "warning" => *severity == "WARNING",
            _ => true,
        })
    }

    fn force_generic_plan(&self) -> bool {
        matches!(self.settings.get(Key::PlanCacheMode),
            Some(Setting::Text(mode)) if mode == "force_generic_plan")
    }

    pub fn query(
        &mut self,
        query: &[u8],
        prepared: Option<(&PreparedMetadata, &[ScalarValue])>,
        failed_transaction: bool,
        mut emit: impl FnMut(&[crate::SelectColumn], Vec<Vec<ScalarValue>>, ObjectNames<'_>) -> error::Result<()>,
    ) -> error::Result<Reply> {
        let track = self.settings.boolean(Key::TrackActivities);
        let activity = self.backend_activity.as_ref().map(|backend| backend.start(query, track));
        let identify = track && activity.is_some()
            && matches!(self.settings.get(Key::ComputeQueryId), Some(Setting::Text(value)) if value == "on");
        self.notices.get_mut().clear();
        if self.active.is_none() { self.portals.clear(); }
        // NOW and LOCALTIMESTAMP see the first command's time, including
        // across savepoints and retries.
        if self.active.is_none() {
            self.set_transaction_timestamp()?;
        }
        let settings = self.compile_settings();
        self.reset_wait_limits();
        let point = (!failed_transaction && prepared.is_none()).then(|| PointRead::recognize(query)).flatten();
        if let Some(point) = point.filter(|point| !identify && self.point_reads.contains(*point, settings)) {
            return self.execute_read(&mut emit, |access, cache| {
                cache.compile(access, point, None, settings)
            });
        }
        let parsed = parse(query, settings)?;
        for message in parsed.precision_warnings() {
            self.notices.get_mut().push(Notice::new("WARNING", sql_error::SqlState::INVALID_PARAMETER_VALUE,
                message.clone()));
        }
        for (original, clipped) in parsed.truncated_identifiers() {
            self.notices.get_mut().push(Notice::new("NOTICE", sql_error::SqlState::NAME_TOO_LONG,
                format!(r#"identifier "{original}" will be truncated to "{clipped}""#)));
        }
        if parsed.is_empty() {
            return Ok(Reply::Empty);
        }
        if let Some((metadata, values)) = prepared {
            let count = parsed.parameter_count().map_err(|_| sql_error::invalid_parameters())?;
            if usize::from(count) != values.len() || metadata.parameters.len() != values.len() {
                return Err(sql_error::invalid_parameters());
            }
            for (value, declaration) in values.iter().zip(&metadata.parameters) {
                if let Some(declaration) = declaration {
                    // Bare regclass text is a name until relation_names::bind
                    // acquires the executing statement's catalog snapshot.
                    if declaration.builtin() == Some(Oid::REGCLASS) && matches!(value.as_bytes(), Ok(Some(_))) {
                        continue;
                    }
                    value.view(declaration).map_err(|_| sql_error::invalid_parameters())?;
                }
            }
        }
        let mut statement = parsed.classify().map_err(|error| parsed.locate(error))?;
        if let Some(activity) = activity.as_ref().filter(|_| identify) {
            let id = match &statement {
                Statement::Select { query, .. } => query.node.query_id(),
                Statement::Write(write) => write.node.query_id(),
                _ => {
                    use std::hash::{DefaultHasher, Hash, Hasher};
                    let mut hash = DefaultHasher::new();
                    query.hash(&mut hash);
                    hash.finish() as i64
                }
            };
            activity.identify(id);
        }
        if failed_transaction {
            check_transaction_exit(&statement)?;
        }
        if prepared.is_none() && matches!(&statement, Statement::Select { .. } | Statement::Write(_)) {
            parsed.check_parameters(0)?;
        }
        let rewritten;
        if let Statement::Select { query, .. } = &mut statement {
            rewritten = self.read_cte_policy(*query, execution_parameters(prepared).0).map_err(|e| parsed.locate(e))?;
            if let Some(node) = &rewritten { query.node = node; }
        }
        // Planning is deferred to execution. Count the selected mode once,
        // after validation, independent of retries or rows returned.
        if let Some((metadata, _)) = prepared {
            metadata.usage.record(metadata.parameters.is_empty() || self.force_generic_plan());
        }
        match statement {
            Statement::Transaction(TransactionCommand::Chain { commit }) => {
                let failed = self.failed_mode.take();
                let mode = failed.or_else(|| self.active.as_ref().map(|tx| self.transaction_mode(tx)))
                    .ok_or_else(|| chain_outside_transaction(commit))?;
                let commit = commit && !failed_transaction && failed.is_none();
                self.transaction(if commit { TransactionCommand::Commit } else { TransactionCommand::Rollback })?;
                self.set_transaction_timestamp()?;
                self.next = mode;
                self.begin()?;
                Ok(Reply::Command(if commit { "COMMIT AND CHAIN" } else { "ROLLBACK AND CHAIN" }, None))
            }
            Statement::Transaction(command) => {
                self.failed_mode = None;
                let (command, tag) = match command {
                    TransactionCommand::Begin(_) => (command, "BEGIN"),
                    TransactionCommand::Start(_) => (command, "START TRANSACTION"),
                    TransactionCommand::PrepareTransaction if !failed_transaction && !self.implicit_block && self.active.is_some() => {
                        use sql_error::{Diagnostic, SqlState};
                        // With no prepared slots, PREPARE ends the block by aborting it.
                        // Temporary object access is rejected before reserving a slot.
                        let temporary = self.temporary.get().is_some_and(catalog::TemporaryNamespace::was_accessed);
                        self.transaction(TransactionCommand::Rollback)?;
                        if temporary {
                            return Err(Diagnostic::error(SqlState::FEATURE_NOT_SUPPORTED,
                                "cannot PREPARE a transaction that has operated on temporary objects").into());
                        }
                        let mut error = Diagnostic::error(SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                            "prepared transactions are disabled");
                        error.hint = Some(r#"Set "max_prepared_transactions" to a nonzero value."#.into());
                        return Err(error.into());
                    }
                    TransactionCommand::Commit if !failed_transaction => (command, "COMMIT"),
                    _ => (TransactionCommand::Rollback, "ROLLBACK"),
                };
                if !failed_transaction && (self.implicit_block || self.active.is_none()) && !matches!(command, TransactionCommand::Begin(_) | TransactionCommand::Start(_)) {
                    self.notices.borrow_mut().push(Notice::new("WARNING", sql_error::SqlState::NO_ACTIVE_SQL_TRANSACTION,
                        "there is no transaction in progress".into()));
                }
                self.transaction(command).map(|()| Reply::Command(tag, None))
            },
            Statement::Session(SessionCommand::ShowParameter(name)) => {
                self.emit_rows(self.show_parameter(name)?, &mut emit)
            }
            Statement::Session(SessionCommand::Identity { local, authorization, name }) => {
                let role = if let Some(name) = name {
                    let name = std::str::from_utf8(name)?;
                    let access = self.read_access()?;
                    let resolver = access.resolver()?;
                    let (id, superuser) = resolver.role_identity(name)?;
                    let session = self.settings.session_role();
                    if !authorization && !self.settings.session_superuser() && session != id.0
                        && !resolver.has_role_id(catalog::Oid(session), id, "SET")? {
                        return Err(sql_error::Diagnostic::error(sql_error::SqlState::INSUFFICIENT_PRIVILEGE,
                            format!(r#"permission denied to set role "{name}""#)).into());
                    }
                    Some((id.0, name.to_owned(), superuser))
                } else { None };
                self.settings.set_identity(authorization, role, local, self.active.is_some());
                Ok(Reply::Command(if name.is_some() { "SET" } else { "RESET" }, None))
            }
            Statement::Session(SessionCommand::Cursor(node)) => {
                if let Some(command) = node.cursor_command() {
                    if self.portals.contains(std::str::from_utf8(node.as_text())?) {
                        return self.run_cursor(command, &mut emit);
                    }
                }
                self.cursor(node, query, &mut emit).map_err(|err| parsed.locate(err))
            }
            Statement::Session(SessionCommand::LockRelation(lock)) => {
                use engine::ObjectLockMode as Mode;
                use parser::RelationLockMode::*;
                if self.active.is_none() {
                    return Err(crate::diagnostic::no_transaction());
                }
                let mode = match lock.mode {
                    AccessShare => Mode::AccessShare,
                    RowShare => Mode::RowShare,
                    RowExclusive => Mode::RowExclusive,
                    ShareUpdateExclusive => Mode::ShareUpdateExclusive,
                    Share => Mode::Share,
                    ShareRowExclusive => Mode::ShareRowExclusive,
                    Exclusive => Mode::Exclusive,
                    AccessExclusive => Mode::AccessExclusive,
                };
                let access = self.read_access()?;
                for (target, only) in lock.targets() {
                    let name = crate::rows::table_name(crate::TableReference {
                        schema: target.schema.map(parser::Node::as_text),
                        name: target.table.as_text(),
                    })?;
                    access.lock_table(name, mode, only, lock.nowait)?;
                }
                Ok(Reply::Command("LOCK TABLE", None))
            }
            Statement::Session(SessionCommand::LoadLibrary(name)) => {
                // Only activate the linked language handler. Never open a client-supplied path.
                if name != b"plpgsql" {
                    return Err(sql_error::unsupported());
                }
                use sql_types::postgres::routines::{PLPGSQL_LANGUAGE, RoutineLanguage};
                self.instance.languages.handler(RoutineLanguage::Procedural(PLPGSQL_LANGUAGE))?;
                for name in self.settings.load_plpgsql() {
                    let mut notice = Notice::new("WARNING", sql_error::SqlState::INVALID_NAME,
                        format!(r#"invalid configuration parameter name "{name}", removing it"#));
                    notice.detail = Some(r#""plpgsql" is now a reserved prefix."#.into());
                    self.notices.get_mut().push(notice);
                }
                Ok(Reply::Command("LOAD", None))
            }
            Statement::Session(SessionCommand::SetParameter(action)) => {
                let local = action.kind() == parser::NodeKind::SetLocalParameter;
                if local && self.active.is_none() {
                    self.notices.get_mut().push(Notice::new("WARNING", sql_error::SqlState::NO_ACTIVE_SQL_TRANSACTION,
                        "SET LOCAL can only be used in transaction blocks".into()));
                }
                if let Some(name) = self.custom_name(action.as_text())? {
                    let value = match parser::setting_assignments(action) {
                        [] => "",
                        [node] if node.kind() == parser::NodeKind::Null => {
                            return Err(Self::invalid_null_parameter(name));
                        }
                        [node] if node.kind() == parser::NodeKind::ParameterFromCurrent => {
                            self.settings.custom(name).ok_or_else(|| crate::diagnostic::unknown_variable(name.as_bytes()))?
                        }
                        [node] => std::str::from_utf8(node.as_text()).map_err(|_| sql_error::syntax())?,
                        _ => return Err(sql_error::Diagnostic::error(sql_error::SqlState::INVALID_PARAMETER_VALUE,
                            format!("SET {name} takes only one argument")).into()),
                    }.to_owned();
                    self.settings.assign_custom(name, &value, local, self.active.is_some());
                } else {
                    let key = Self::session_key(action.as_text())?;
                    let value = self.parameter_input(key, action)?;
                    self.apply_setting(key, value, local)?;
                }
                Ok(Reply::Command("SET", None))
            }
            Statement::Session(SessionCommand::ResetParameter(name)) => {
                if name.eq_ignore_ascii_case(b"all") {
                    self.settings.reset_all(self.active.is_some());
                } else if let Some(name) = self.custom_name(name)? {
                    self.settings.assign_custom(name, "", false, self.active.is_some());
                } else {
                    let key = Self::session_key(name)?;
                    if matches!(key, Key::TransactionIsolation | Key::TransactionReadOnly | Key::TransactionDeferrable) {
                        return Err(sql_error::Diagnostic::error(sql_error::SqlState::FEATURE_NOT_SUPPORTED,
                            format!(r#"parameter "{}" cannot be reset"#, key.name())).into());
                    }
                    self.apply_setting(key, None, false)?;
                }
                Ok(Reply::Command("RESET", None))
            }
            Statement::Session(SessionCommand::AlterDefaults { database, role, action }) => {
                self.alter_defaults(database, role, action)?;
                Ok(Reply::Command(if role.is_some() { "ALTER ROLE" } else { "ALTER DATABASE" }, None))
            }
            Statement::Session(SessionCommand::Prepare { name, query: body, offset, types }) => {
                self.prepare_named(name, query, body, types).map_err(|e| parsed.locate_body(offset, e))?;
                Ok(Reply::Command("PREPARE", None))
            }
            Statement::Session(SessionCommand::Execute { name, args, explain }) => {
                let statement = self.require_statement(name, args.len())?;
                let values = self.execute_arguments(&self.read_access()?, &statement.metadata, args)
                    .map_err(|err| parsed.locate(err))?;
                let parsed = statement.parse(settings)?;
                match parsed.classify()? {
                    Statement::Select { query, explain: None } => {
                        let types = Parameters::Prepared(&statement.metadata.parameters);
                        if let Some(options) = explain {
                            let compile = |access: &Access<'_>| {
                                let (plan, origins, choice) = prepared::plan(access, query, &statement.metadata, &values, true)?;
                                Ok((plan, origins.ok_or_else(sql_error::invalid_row)?, choice))
                            };
                            let rows = if options.analyze {
                                self.mode_fixed = true;
                                let implicit = self.autocommit() && self.active.is_none();
                                self.with_statement(implicit, |session, access, _, control, pending| {
                                    let start = options.summary.then(std::time::Instant::now);
                                    let (plan, origins, choice) = compile(access)?;
                                    let bound = crate::relation_names::bind(access, types, &values)?;
                                    let mut run = explain::Analysis::new(session, control, pending, &bound, options);
                                    explain::Summary::planned(&mut run.summary, start);
                                    let description = origins.prepared(access, &plan, &choice, &values, options, Some(&mut run))?;
                                    run.output(description)
                                })?
                            } else {
                                self.with_read_access(
                                    |access, _| explain::Summary::planning(options.summary, || compile(access)),
                                    |_, access, ((plan, origins, choice), summary)| {
                                        let description = origins.prepared(access, &plan, &choice, &values, options, None)?;
                                        description.rows(options.json, None, summary.as_ref())
                                    },
                                )?
                            };
                            return self.emit_rows(rows, &mut emit);
                        }
                        self.execute_read(&mut emit, |access, _| {
                            let (plan, _, choice) = prepared::plan(access, query, &statement.metadata, &values, false)?;
                            let values = crate::relation_names::bind(access, types, &values)?.into_owned();
                            Ok(ReadExecution::Prepared(plan, values, choice))
                        }).map_err(|err| match err.downcast::<sql_error::LocatedDiagnostic>() {
                            // The recompiled SQL belongs to PREPARE. Its offset
                            // cannot be applied to the current EXECUTE text.
                            Ok(located) => located.diagnostic.into(),
                            Err(error) => error,
                        })
                    }
                    Statement::Write(write) if matches!(write.node.kind(), parser::NodeKind::Insert | parser::NodeKind::Update | parser::NodeKind::Delete | parser::NodeKind::Merge) && let Some(options) = explain => {
                        let rows = self.explain_named_write(write, &statement.metadata, &values, options)?;
                        self.emit_rows(rows, &mut emit)
                    }
                    _ if explain.is_some() => Err(sql_error::unsupported()),
                    Statement::Ddl(command @ crate::ddl::DdlStatement::CreateAs { .. }) if values.is_empty() => {
                        self.ddl(command, &parsed)
                    }
                    Statement::Write(write) => {
                        self.mode_fixed = true;
                        statement.metadata.usage.record(values.is_empty() || self.force_generic_plan());
                        self.write(write, Some((&statement.metadata, &values)), &mut emit)
                            .map(|(reply, _)| reply)
                            .map_err(|err| parsed.locate(err))
                    }
                    _ => Err(sql_error::unsupported()),
                }
            }
            Statement::Session(SessionCommand::Deallocate(name)) => self.deallocate(name),
            Statement::Session(SessionCommand::DiscardTemp) => {
                self.discard_temp()?;
                Ok(Reply::Command("DISCARD TEMP", None))
            }
            Statement::Session(SessionCommand::DiscardAll) => {
                if self.active.is_some() {
                    return Err(sql_error::Diagnostic::error(sql_error::SqlState::ACTIVE_SQL_TRANSACTION,
                        "DISCARD ALL cannot run inside a transaction block").into());
                }
                self.check_restricted("DISCARD ALL")?;
                self.discard_temp()?;
                self.activity.cursors.get_mut().close("")?;
                self.portals.clear();
                self.settings.set_identity(true, None, false, false);
                self.settings.reset_all(false);
                if self.holds_advisory_locks.replace(false) {
                    self.instance.engine().advisory_unlock_all(self.client_id);
                }
                self.point_reads = PointReads::default();
                *self.sequences.get_mut() = Default::default();
                *self.commands.get_mut() = Default::default();
                Ok(Reply::DiscardAll(std::mem::take(&mut self.statements).into_keys().collect()))
            }
            Statement::Session(SessionCommand::DiscardSequences) => {
                *self.sequences.borrow_mut() = Default::default();
                Ok(Reply::Command("DISCARD SEQUENCES", None))
            }
            Statement::Session(SessionCommand::DeallocateAll) => {
                self.point_reads = PointReads::default();
                Ok(Reply::DeallocateAll(std::mem::take(&mut self.statements).into_keys().collect()))
            }
            Statement::Session(SessionCommand::UseDatabase(_)) => Err(sql_error::unsupported()),
            Statement::Session(SessionCommand::SetNames { charset, collation: None })
                if !charset.eq_ignore_ascii_case(b"utf8mb4") =>
            {
                let charset = std::str::from_utf8(charset).map_err(|_| sql_error::syntax())?;
                let key = Key::ClientEncoding;
                let value = key.parse(charset).map_err(crate::diagnostic::configuration)?;
                self.apply_setting(key, Some(value), false)?;
                Ok(Reply::Command("SET", None))
            }
            Statement::Session(SessionCommand::SetNames { charset, collation }) => {
                let rule = charset::TextCollation::resolve(Some(charset), collation, charset::TextCollation::DEFAULT)
                    .ok_or_else(sql_error::unsupported)?;
                for key in [Key::CharacterSetClient, Key::CharacterSetConnection, Key::CharacterSetResults] {
                    self.apply_setting(key, Some(Setting::Charset(Some(rule.charset()))), false)?;
                }
                self.apply_setting(Key::CollationConnection, Some(Setting::Collation(rule)), false)?;
                Ok(Reply::Command("SET", None))
            }
            Statement::Session(SessionCommand::SetVariable(Some(variable))) => {
                self.set_session(variable).map(|()| Reply::Command("SET", None))
            }
            Statement::Session(SessionCommand::SetGlobalVariables(variables)) => {
                self.set_globals(variables)?;
                Ok(Reply::Command("SET", None))
            }
            Statement::Session(SessionCommand::AlterSystem(changes)) => {
                if self.active.is_some() {
                    return Err(sql_error::Diagnostic::error(sql_error::SqlState::ACTIVE_SQL_TRANSACTION,
                        "ALTER SYSTEM cannot run inside a transaction block").into());
                }
                if changes.is_empty() {
                    self.config.reset_all().map_err(crate::diagnostic::configuration)?;
                } else {
                    self.set_globals(changes)?;
                }
                Ok(Reply::Command("ALTER SYSTEM", None))
            }
            Statement::Session(SessionCommand::ReadVariables { projections, has_row }) => {
                let rows = self.read_variables(projections, has_row.ok_or_else(sql_error::unsupported)?)?;
                self.emit_rows(rows, &mut emit)
            }
            Statement::Session(SessionCommand::ShowVariables { scope, like }) => {
                let rows = self.show_variables(scope, like)?;
                self.emit_rows(rows, &mut emit)
            }
            Statement::Session(SessionCommand::SetConstraints { names, deferred }) => {
                self.set_constraints(&names, deferred)?;
                Ok(Reply::Command("SET CONSTRAINTS", None))
            }
            Statement::Session(SessionCommand::SetTransactionSnapshot(name)) => {
                self.import_snapshot(std::str::from_utf8(name)?)?;
                Ok(Reply::Command("SET", None))
            }
            Statement::Session(SessionCommand::SetTransaction(settings)) => {
                self.set_transaction(settings).map(|()| Reply::Command("SET", None))
            }
            Statement::Session(SessionCommand::Savepoint(point)) => {
                if failed_transaction && self.active.is_none() {
                    return Err(point.missing());
                }
                let tag = match point {
                    SavepointCommand::Create(_) => "SAVEPOINT",
                    SavepointCommand::Rollback(_) => "ROLLBACK TO",
                    SavepointCommand::Release(_) => "RELEASE",
                };
                self.savepoint(point).map(|()| Reply::Command(tag, None))
            }
            Statement::Copy(copy) => self.prepare_copy(copy).map_err(|error| parsed.locate(error)),
            Statement::CopyQuery(copy, source, settings) => self.prepare_copy_query(copy, source, settings).map_err(|error| parsed.locate(error)),
            Statement::Ddl(command) => match self.ddl(command, &parsed)? {
                Reply::Plan(rows) => self.emit_rows(rows, &mut emit),
                reply => Ok(reply),
            },
            Statement::Select { query, explain: Some(parser::query::ExplainFormat::Postgres(options)) } if options.analyze => {
                self.mode_fixed = true;
                if query.node.as_query().is_none() {
                    self.write(query.analyzed_write(options), prepared, &mut emit)
                        .map(|_| Reply::Rows).map_err(|err| parsed.locate(err))
                } else {
                    let implicit = self.autocommit() && self.active.is_none();
                    let params = execution_parameters(prepared);
                    let rows = self.with_statement(implicit, |session, access, writer, control, pending| {
                        session.analyze_query(access, writer, control, pending, query, params, options)
                    }).map_err(|err| parsed.locate(err))?;
                    self.emit_rows(rows, &mut emit)
                }
            }
            Statement::Select { query, explain: Some(parser::query::ExplainFormat::Postgres(options)) } => {
                let (types, _) = execution_parameters(prepared);
                let rows = self.with_read_access(
                    |access, _| explain::describe(access, query, types, options),
                    |_, _, rows| Ok(rows),
                ).map_err(|err| parsed.locate(err))?;
                self.emit_rows(rows, &mut emit)
            }
            Statement::Select { query, explain: None } if query.node.requires_cte_materialization() => {
                self.mode_fixed = true;
                let implicit = self.autocommit() && self.active.is_none();
                let ((columns, rows), labels) = self.with_statement(implicit, |session, access, writer, control, pending| {
                    let rows = session.execute_writable_query(access, writer, control, pending, query,
                        execution_parameters(prepared))?;
                    if let Some((metadata, _)) = prepared {
                        metadata.validate_result(&rows.0)?;
                    }
                    let labels = write::returning_labels(access, Some(&rows))?;
                    Ok((rows, labels))
                }).map_err(|err| parsed.locate(err))?;
                emit(&columns, rows, ObjectNames::new(Some(Labels::Saved(&labels))))?;
                Ok(Reply::Rows)
            }
            Statement::Select {
                query,
                explain: None,
            } => self
                .read(query, prepared, point, &mut emit)
                .map_err(|err| parsed.locate(err)),
            Statement::Write(write) => {
                self.mode_fixed = true;
                let positioned = self.positioned_write(write.node)?;
                let write = crate::WriteSource { node: positioned.as_ref().unwrap_or(write.node), ..write };
                self.write(write, prepared, &mut emit).map(|(reply, _)| reply)
                    .map_err(|err| parsed.locate(err))
            }
            _ => Err(sql_error::unsupported()),
        }
    }

    fn read(
        &mut self,
        query: crate::QuerySource<'_>,
        prepared: Option<(&PreparedMetadata, &[ScalarValue])>,
        point: Option<PointRead<'_>>,
        emit: &mut impl FnMut(
            &[crate::SelectColumn],
            Vec<Vec<ScalarValue>>,
            ObjectNames<'_>,
        ) -> error::Result<()>,
    ) -> error::Result<Reply> {
        let (types, parameters) = execution_parameters(prepared);
        if query.node.contains_query_lock() {
            return self.locking_read(emit, |access, _| {
                let plan = plan_read(access, query, types, ScanParameters::Execute(parameters))?;
                let parameters = crate::relation_names::bind(access, types, parameters)?.into_owned();
                Ok(ReadExecution::Ordinary(plan, parameters))
            });
        }
        let settings = self.compile_settings();
        let Some(Setting::Text(mode)) = self.settings.get(Key::PlanCacheMode) else { unreachable!() };
        let generic = mode == "force_generic_plan";
        let custom = mode == "force_custom_plan";
        self.execute_read(emit, |access, cache| {
            if let Some(point) = point {
                return cache.compile(access, point, Some(query), settings);
            }
            if let Some((metadata, [value])) = prepared {
                if generic && matches!(metadata.parameters.as_slice(), [Some(ty)]
                    if matches!(ty.oid(), Oid::INT2 | Oid::INT4 | Oid::INT8))
                    && PointRead::parameterized(query.source)
                {
                    return cache.generic(access, query, metadata, value);
                }
            }
            let mut plan = plan_read(access, query, types, ScanParameters::Execute(parameters))?;
            let parameters = crate::relation_names::bind(access, types, parameters)?.into_owned();
            if custom && !parameters.is_empty() {
                plan.specialize_primary_key(&parameters);
            }
            Ok(ReadExecution::Ordinary(plan, parameters))
        })
    }

    fn sort_target(&self) -> usize {
        self.settings.work_mem_bytes()
    }

    // Lock waits can restart this statement. Never expose a partial
    // result or session changes from a discarded snapshot.
    fn locking_read(
        &mut self,
        emit: &mut impl FnMut(&[crate::SelectColumn], Vec<Vec<ScalarValue>>, ObjectNames<'_>) -> error::Result<()>,
        mut compile: impl FnMut(&Access<'_>, &mut PointReads) -> error::Result<ReadExecution>,
    ) -> error::Result<Reply> {
        self.mode_fixed = true;
        let implicit = self.active.is_none() && self.autocommit();
        let ((columns, rows), labels) = self.with_statement(implicit, |session, access, _, control, pending| {
            let execution = compile(access, &mut PointReads::default())?;
            let (plan, parameters) = execution.parts();
            let checks = RefCell::new(crate::rows::DeferredChecks::default());
            let functions = functions::Calls::new(session, access).with_checks(&checks);
            let limit = output_batch_size(plan, access)?;
            let mut rows = Vec::new();
            let mut retained = 0;
            functions.evaluate(|eval| {
                plan.execute(parameters, access, control, eval, |mut batches| {
                    while let Some(batch) = batches.next_batch(limit)? {
                        control.account_rows(&mut retained, &batch)?;
                        rows.extend(batch);
                    }
                    Ok(())
                })
            })?;
            // As for RETURNING, capture names before releasing the snapshot.
            // with_statement publishes settings only for the winning attempt.
            let output = (functions.output_columns(plan.columns(), &rows)?.into_owned(), rows);
            let labels = write::returning_labels(access, Some(&output))?;
            pending.append(checks.into_inner());
            Ok((output, labels))
        })?;
        emit(&columns, rows, ObjectNames::new(Some(Labels::Saved(&labels))))?;
        Ok(Reply::Rows)
    }

    fn execute_read(
        &mut self,
        emit: &mut impl FnMut(&[crate::SelectColumn], Vec<Vec<ScalarValue>>, ObjectNames<'_>) -> error::Result<()>,
        compile: impl Fn(&Access<'_>, &mut PointReads) -> error::Result<ReadExecution>,
    ) -> error::Result<Reply> {
        self.mode_fixed = true;
        let implicit = self.active.is_none() && self.autocommit();
        let probe = self.cancellation_probe();
        let control = self.read_control(&probe).with_sort_target(self.sort_target());
        let checks = RefCell::new(crate::rows::DeferredChecks::default());
        let mut run = |session: &Session, access: &Access<'_>, execution: ReadExecution| {
            let functions = functions::Calls::new(session, access).with_checks(&checks);
            if let ReadExecution::Prepared(_, _, choice) = &execution { choice.record(); }
            let (plan, parameters) = execution.parts();
            let columns = plan.columns();
            let mode = parallel::Mode::for_plan(access, plan);
            functions.run_read(plan, parameters, control, mode, |batch| {
                let output = functions.output_columns(columns, &batch)?;
                emit(&output, batch, ObjectNames::new(Some(Labels::Live(session, access))))
            })?;
            Ok::<_, error::Error>((columns.to_vec(), functions.changes()))
        };
        // Even a single read can observe one side of a serialization
        // cycle. Its predicates must survive until overlapping writers end.
        if implicit && self.next_isolation() != Isolation::Serializable {
            let reads = RefCell::new(catalog::StatementReads::default());
            let access = Access {
                memory: &self.memory,
                statement: None,
                prepared: Some(&self.statements),
                cursors: Some(crate::session::cursor::View { sql: &self.activity.cursors, procedural: &self.portals }),
                commands: Some(&self.commands),
                settings: Some((self.config.as_ref(), &self.settings)),
                path: catalog::SearchPath::new(self.settings.search_path(), self.settings.current_user())
                    .with_temporary(self.temporary.get()),
                statement_settings: None,
                bindings: Default::default(),
                common: &[], transition_tables: &[],
                instance: &self.instance,
                owner: None,
                reads: Some(&reads),
                snapshot: self.instance.engine().snapshot(None)?,
            };
            let execution = compile(&access, &mut self.point_reads);
            if execution.as_ref().is_ok_and(|plan| plan.parts().0.locks_rows) {
                drop(access);
                return self.locking_read(emit, compile);
            }
            let requires_owner = execution.as_ref().is_ok_and(|plan| plan.parts().0.requires_transaction);
            if let Some(_locks) = if requires_owner { None } else { access.snapshot.try_statement_locks(reads.take().into_keys())? } {
                self.next = TransactionOverrides::default();
                let (columns, changes) = run(self, &access, execution?)?;
                emit(&columns, Vec::new(), ObjectNames::new(None))?;
                self.publish_read(changes, control)?;
                return Ok(Reply::Rows);
            }
        }
        // Rebind under a normal owner when a lock needs to wait. No rows
        // have been sent. The entire query uses one post-wait data view.
        // The transaction-bound expansion can see a newly replaced view.
        // Switch before the first batch and rebind in a statement context.
        let output = self.read_with_checks(&compile, |session, access, execution| {
            if execution.parts().0.locks_rows { return Ok(None); }
            run(session, access, execution).map(Some)
        }, Some(&checks))?;
        let Some((columns, changes)) = output else {
            return self.locking_read(emit, compile);
        };
        if !implicit {
            self.deferred.finish_command(checks.into_inner(), &self.activity.constraints);
        }
        emit(&columns, Vec::new(), ObjectNames::new(None))?;
        self.publish_read(changes, control)?;
        Ok(Reply::Rows)
    }

    fn with_read_access<P, T>(
        &mut self,
        compile: impl Fn(&Access<'_>, &mut PointReads) -> error::Result<P>,
        run: impl FnMut(&Session, &Access<'_>, P) -> error::Result<T>,
    ) -> error::Result<T> {
        self.read_with_checks(compile, run, None)
    }

    fn read_with_checks<P, T>(
        &mut self,
        compile: impl Fn(&Access<'_>, &mut PointReads) -> error::Result<P>,
        mut run: impl FnMut(&Session, &Access<'_>, P) -> error::Result<T>,
        checks: Option<&RefCell<crate::rows::DeferredChecks>>,
    ) -> error::Result<T> {
        let temporary = self.active.is_none() && self.autocommit();
        if self.active.is_none() {
            self.active = Some(self.begin_transaction(!temporary)?);
        }
        let result = (|| {
            let mut access = Access {
                memory: &self.memory,
                statement: None,
                prepared: Some(&self.statements),
                cursors: Some(crate::session::cursor::View { sql: &self.activity.cursors, procedural: &self.portals }),
                commands: Some(&self.commands),
                settings: Some((self.config.as_ref(), &self.settings)),
                path: catalog::SearchPath::new(self.settings.search_path(), self.settings.current_user())
                    .with_temporary(self.temporary.get()),
                statement_settings: None,
                bindings: Default::default(),
                common: &[], transition_tables: &[],
                owner: self.active.as_ref(),
                reads: None,
                instance: &self.instance,
                snapshot: self.instance.engine().snapshot(self.active.as_ref())?,
            };
            let refresh = access.owner.is_some_and(|tx| can_rebind_statement(tx.isolation(), temporary));
            let owner = if temporary { None } else { access.owner };
            let mut execution = compile(&access, &mut self.point_reads);
            if refresh {
                // A nested view may have changed while we waited for its lock.
                // Rebuild the whole reference chain under the retained locks.
                // Never repeat execution or advance a repeatable-read snapshot.
                for _ in 0..8 {
                    let current = self.instance.engine().snapshot(owner)?;
                    let stale = execution.as_ref().err().and_then(engine::transaction_failure)
                        == Some(error::transaction::Failure::StaleSchema);
                    if current.version() <= access.snapshot.version()
                        || (!stale && !access.needs_rebind(&execution)?)
                    {
                        break;
                    }
                    access.bindings.get_mut().clear();
                    access.snapshot = current;
                    execution = compile(&access, &mut self.point_reads);
                }
            }
            let execution = execution?;
            if refresh {
                access.snapshot = self.instance.engine().snapshot(owner)?;
            }
            self.activity.constraints.attempt(|| run(self, &access, execution))
        })();
        if temporary {
            let command = if result.is_ok() {
                if let Some(checks) = checks { self.deferred.append(checks.take()); }
                TransactionCommand::Commit
            } else {
                TransactionCommand::Rollback
            };
            let finish = self.transaction(command);
            result.and_then(|value| finish.map(|()| value))
        } else {
            result
        }
    }

    fn set_globals(&self, assignments: Vec<VariableAssignment<'_>>) -> error::Result<()> {
        let snapshot = self.config.snapshot();
        let changes = assignments.into_iter().map(|assignment| {
            let key = Key::named(assignment.name).ok_or_else(|| crate::diagnostic::unknown_variable(assignment.name))?;
            let value = self.setting_input(assignment.value, &snapshot.effective)?;
            Ok(Change::new(key, value))
        }).collect::<error::Result<Vec<_>>>()?;
        self.update_global(&changes)
    }

    fn update_global(&self, changes: &[Change]) -> error::Result<()> {
        self.config.update(changes).map_err(crate::diagnostic::configuration)
    }

    fn variable<'a>(&'a self, name: &[u8], scope: VariableScope, global: &'a variables::Settings)
        -> error::Result<&'a Setting>
    {
        let key = Key::named(name).ok_or_else(|| crate::diagnostic::unknown_variable(name))?;
        match scope {
            VariableScope::Global => Ok(global.get(key)),
            VariableScope::Session => self.settings.get(key).ok_or_else(|| crate::diagnostic::unknown_variable(name)),
            VariableScope::Default => Ok(self.settings.get(key).unwrap_or_else(|| global.get(key))),
        }
    }

    fn setting_input(&self, value: VariableValue<'_>, global: &variables::Settings) -> error::Result<Option<Input>> {
        let text = match value {
            VariableValue::Reference(name, scope) => match self.variable(name, scope, global)? {
                Setting::Charset(None) => return Ok(Some(Input::Null)),
                value => value.to_string(),
            },
            VariableValue::Default => return Ok(None),
            VariableValue::Null => return Ok(Some(Input::Null)),
            VariableValue::Integer(value) => value.to_string(),
            VariableValue::Text(value) => std::str::from_utf8(value)
                .map_err(|_| sql_error::unsupported())?.to_owned(),
            VariableValue::Decimal { text, negative } => {
                let text = std::str::from_utf8(text).map_err(|_| sql_error::unsupported())?;
                if negative { format!("-{text}") } else { text.to_owned() }
            }
            VariableValue::Invalid => return Err(sql_error::unsupported()),
        };
        Ok(Some(Input::Text(text)))
    }

    fn set_session(&mut self, variable: VariableAssignment<'_>) -> error::Result<()> {
        let key = Self::session_key(variable.name)?;
        let snapshot = self.config.snapshot();
        let value = self.setting_input(variable.value, &snapshot.effective)?
            .map(|input| input.parse(key)).transpose().map_err(crate::diagnostic::configuration)?;
        self.apply_setting(key, value, false)
    }

    fn check_parameter_access(&self, key: Key) -> error::Result<()> {
        if (key.superuser_only() || key == Key::MaxStackDepth) && !self.execution_settings().superuser() {
            return Err(sql_error::Diagnostic::error(
                sql_error::SqlState::INSUFFICIENT_PRIVILEGE,
                format!(r#"permission denied to set parameter "{}""#, key.name()),
            ).into());
        }
        Ok(())
    }

    pub(crate) fn local_buffer_limit(&self) -> error::Result<usize> {
        let Some(Setting::Integer(n)) = self.execution_settings().get(Key::TempBuffers) else {
            return Err(sql_error::invalid_row());
        };
        Ok(*self.local_buffers.get_or_init(|| *n) as usize)
    }

    fn check_local_buffers(&self, value: &Setting) -> error::Result<()> {
        if let (Some(limit), Setting::Integer(requested)) = (self.local_buffers.get(), value) {
            if limit != requested {
                let mut error = sql_error::Diagnostic::error(sql_error::SqlState::INVALID_PARAMETER_VALUE,
                    format!(r#"invalid value for parameter "temp_buffers": {requested}"#));
                error.detail = Some(r#""temp_buffers" cannot be changed after any temporary tables have been accessed in the session."#.into());
                return Err(error.into());
            }
        }
        Ok(())
    }

    fn apply_setting(&mut self, key: Key, change: Option<Setting>, local: bool) -> error::Result<()> {
        self.check_parameter_access(key)?;
        if local && self.active.is_none() { return Ok(()); }
        let value = change.as_ref().unwrap_or_else(|| self.settings.reset_value(key)).clone();
        if key == Key::TempBuffers { self.check_local_buffers(&value)?; }
        if key == Key::Autocommit && value == Setting::Bool(true) && !self.autocommit() {
            self.transaction(TransactionCommand::Commit)?;
        }
        match key {
            Key::TransactionDeferrable => {
                let Setting::Bool(value) = value else { unreachable!() };
                return self.set_deferrable(value);
            }
            // These names describe only the current transaction. Future
            // transactions use the corresponding default_transaction_* keys.
            Key::TransactionIsolation => {
                let Setting::Isolation(level) = value else { unreachable!() };
                let isolation = change.is_some().then(|| transaction_isolation(level)).unwrap_or_else(|| self.isolation());
                return self.set_active_mode(Some(isolation), None);
            }
            Key::TransactionReadOnly => {
                let Setting::Bool(read_only) = value else { unreachable!() };
                return self.set_active_mode(None, Some(if change.is_some() { read_only } else { self.read_only() }));
            }
            _ => {}
        }
        self.settings.assign(key, change, local, self.active.is_some());
        Ok(())
    }

    fn autocommit(&self) -> bool {
        self.settings.boolean(Key::Autocommit)
    }

    fn isolation(&self) -> Isolation {
        transaction_isolation(self.settings.isolation())
    }

    fn next_isolation(&self) -> Isolation {
        self.next.isolation.unwrap_or_else(|| self.isolation())
    }

    fn read_only(&self) -> bool {
        self.settings.boolean(Key::TransactionReadOnly)
    }

    fn emit_rows(
        &self,
        (columns, rows): QueryRows,
        emit: &mut impl FnMut(&[crate::SelectColumn], Vec<Vec<ScalarValue>>, ObjectNames<'_>) -> error::Result<()>,
    ) -> error::Result<Reply> {
        emit(&columns, rows, ObjectNames::new(None))?;
        Ok(Reply::Rows)
    }

    fn read_variables(&self, projections: Vec<VariableProjection<'_>>, has_row: bool)
        -> error::Result<QueryRows>
    {
        let snapshot = self.config.snapshot();
        let mut columns = Vec::with_capacity(projections.len());
        let mut row = Vec::with_capacity(projections.len());
        for projection in projections {
            let (ty, value) = match projection.value.ok_or_else(sql_error::unsupported)? {
                SessionValue::Version => sql_value(snapshot.effective.get(Key::Version)),
                SessionValue::VersionComment => sql_value(snapshot.effective.get(Key::VersionComment)),
                SessionValue::Variable(name, scope) => sql_value(self.variable(name, scope, &snapshot.effective)?),
            }?;
            columns.push(system_view::column(projection.name.ok_or_else(sql_error::unsupported)?, ty));
            row.push(value);
        }
        Ok((columns, if has_row { vec![row] } else { Vec::new() }))
    }

    fn show_variables(&self, scope: VariableScope, like: Option<(&[u8], &[u8])>)
        -> error::Result<QueryRows>
    {
        let snapshot = self.config.snapshot();
        let mut rows = Vec::new();
        for key in Key::all() {
            if let Some((pattern, escape)) = like {
                if !matches_pattern(key.name().as_bytes(), pattern, escape)? {
                    continue;
                }
            }
            let value = if scope == VariableScope::Global {
                snapshot.effective.get(key)
            } else {
                self.settings.get(key).unwrap_or_else(|| snapshot.effective.get(key))
            };
            rows.push(vec![system_view::text(key.name()), system_view::text(value.to_string())]);
        }
        Ok((vec![
            system_view::column(b"Variable_name", Oid::TEXT),
            system_view::column(b"Value", Oid::TEXT),
        ], rows))
    }

    fn set_active_mode(&mut self, isolation: Option<Isolation>, read_only: Option<bool>) -> error::Result<()> {
        let Some(tx) = self.active.as_mut() else { return Ok(()) };
        let isolation = isolation.unwrap_or_else(|| tx.isolation());
        let read_only = read_only.unwrap_or_else(|| tx.is_read_only());
        if isolation == tx.isolation() && read_only == tx.is_read_only() {
            return Ok(());
        }
        if !read_only && tx.is_read_only() {
            let reason = if self.settings.last_savepoint().is_some() {
                Some("cannot set transaction read-write mode inside a read-only transaction")
            } else if self.mode_fixed {
                Some("transaction read-write mode must be set before any query")
            } else { None };
            if let Some(reason) = reason {
                return Err(sql_error::Diagnostic::error(sql_error::SqlState::ACTIVE_SQL_TRANSACTION, reason).into());
            }
        }
        let tightening = isolation == tx.isolation() && read_only && !tx.is_read_only();
        if (self.mode_fixed && !tightening) || !self.instance.engine().try_set_mode(tx, isolation, read_only)? {
            return Err(sql_error::Diagnostic::error(sql_error::SqlState::ACTIVE_SQL_TRANSACTION,
                "transaction mode must be set before the first query").into());
        }
        Ok(())
    }

    pub(crate) fn reference_query(&self, tx: &engine::Transaction, fk: &catalog::ForeignKey) -> error::Result<String> {
        let snapshot = self.instance.engine().catalog_snapshot(tx)?;
        Ok(self.instance.catalog()?.reference_query(&snapshot, fk)?)
    }

    pub(crate) fn statement_catalog(&self) -> error::Result<catalog::DatabaseCatalog<'_>> {
        self.instance.catalog()
    }

    pub(crate) fn defers(&self, key: &catalog::ForeignKey) -> bool {
        self.activity.constraints.defers(key.oid, key.timing)
    }

    pub(crate) fn defers_constraint(&self, oid: catalog::Oid, timing: catalog::ConstraintTiming) -> bool {
        self.activity.constraints.defers(oid, timing)
    }

    fn set_constraints(&mut self, names: &[crate::TableReference<'_>], deferred: bool) -> error::Result<()> {
        let generated = self.activity.constraints.attempt(|| {
            self.change_constraints(&self.read_access()?, names, deferred)
        })?;
        self.deferred.finish_command(generated, &self.activity.constraints);
        Ok(())
    }

    fn change_constraints(
        &self, access: &Access<'_>, names: &[crate::TableReference<'_>], deferred: bool,
    ) -> error::Result<crate::rows::DeferredChecks> {
        use sql_error::{Diagnostic, SqlState};
        let mut selected = None;
        if !names.is_empty() {
            let resolver = access.resolver()?;
            let mut ids = std::collections::BTreeSet::new();
            for &target in names {
                let name = crate::rows::table_name(target)?;
                let matches = resolver.named_constraints(name)?;
                if matches.is_empty() {
                    return Err(Diagnostic::error(SqlState::UNDEFINED_OBJECT,
                        format!(r#"constraint "{}" does not exist"#, name.table)).into());
                }
                for (id, deferrable) in matches {
                    if deferrable {
                        ids.insert(id);
                    } else if deferred {
                        return Err(Diagnostic::error(SqlState::WRONG_OBJECT_TYPE,
                            format!(r#"constraint "{}" is not deferrable"#, name.table)).into());
                    }
                }
            }
            selected = Some(ids);
        }
        let Some(tx) = access.owner else {
            self.notices.borrow_mut().push(Notice::new("WARNING", SqlState::NO_ACTIVE_SQL_TRANSACTION,
                "SET CONSTRAINTS can only be used in transaction blocks".into()));
            return Ok(Default::default());
        };
        self.activity.constraints.set_mode(selected.as_ref(), deferred);
        if deferred {
            return Ok(Default::default());
        }
        self.activity.constraints.validate_selected(self, &self.instance, tx, self.search_path(), selected.as_ref(), false)
    }

    fn set_deferrable(&mut self, value: bool) -> error::Result<()> {
        if self.active.is_none() { return Ok(()); }
        let error = if self.settings.last_savepoint().is_some() {
            Some("cannot be called within a subtransaction")
        } else if self.mode_fixed {
            Some("must be called before any query")
        } else { None };
        if let Some(error) = error {
            return Err(sql_error::Diagnostic::error(sql_error::SqlState::ACTIVE_SQL_TRANSACTION,
                format!("SET TRANSACTION [NOT] DEFERRABLE {error}")).into());
        }
        self.settings.assign(Key::TransactionDeferrable, Some(Setting::Bool(value)), true, true);
        Ok(())
    }

    fn import_snapshot(&mut self, name: &str) -> error::Result<()> {
        use engine::SnapshotImport::*;
        use sql_error::{Diagnostic, SqlState};
        let started = || Diagnostic::error(SqlState::ACTIVE_SQL_TRANSACTION,
            "SET TRANSACTION SNAPSHOT must be called before any query");
        if self.active.is_none() || self.implicit_block {
            self.notices.get_mut().push(Notice::new("WARNING", SqlState::NO_ACTIVE_SQL_TRANSACTION,
                "SET TRANSACTION can only be used in transaction blocks".into()));
        }
        if self.active.is_some() && (self.mode_fixed || self.settings.last_savepoint().is_some()) {
            return Err(started().into());
        }
        if self.active.as_ref().map_or_else(|| self.next_isolation(), |tx| tx.isolation()) == Isolation::ReadCommitted {
            return Err(Diagnostic::error(SqlState::FEATURE_NOT_SUPPORTED,
                "a snapshot-importing transaction must have isolation level SERIALIZABLE or REPEATABLE READ").into());
        }
        if !name.bytes().all(|c| matches!(c, b'0'..=b'9' | b'A'..=b'F' | b'-')) {
            return Err(Diagnostic::error(SqlState::INVALID_PARAMETER_VALUE,
                format!(r#"invalid snapshot identifier: "{name}""#)).into());
        }
        let missing = || Diagnostic::error(SqlState::UNDEFINED_OBJECT, format!(r#"snapshot "{name}" does not exist"#));
        let (owner, ordinal) = snapshot_key(name).ok_or_else(missing)?;
        let implicit = self.active.is_none();
        if implicit { self.begin()?; }
        let result = (|| {
            let tx = self.active.as_ref().ok_or_else(sql_error::invalid_row)?;
            let database = self.instance.catalog()?.database_oid().0;
            let reason = match self.instance.engine().import_snapshot(tx, database, owner, ordinal)? {
                Installed => return Ok(()),
                Missing => return Err(missing().into()),
                AlreadyStarted => return Err(started().into()),
                DifferentDatabase => "cannot import a snapshot from a different database",
                NotSerializable => "a serializable transaction cannot import a snapshot from a non-serializable transaction",
                ReadOnlySource => "a non-read-only serializable transaction cannot import a snapshot from a read-only transaction",
            };
            Err(Diagnostic::error(SqlState::FEATURE_NOT_SUPPORTED, reason).into())
        })();
        self.mode_fixed = result.is_ok();
        if implicit { self.finish_simple_block(result.is_ok())?; }
        result
    }

    fn set_transaction(&mut self, settings: TransactionSetting) -> error::Result<()> {
        let read_only = match settings.access {
            TransactionAccess::Default => None,
            TransactionAccess::ReadOnly => Some(true),
            TransactionAccess::ReadWrite => Some(false),
        };
        let isolation = match settings.isolation {
            TransactionIsolation::Default => None,
            TransactionIsolation::ReadCommitted => Some(Isolation::ReadCommitted),
            TransactionIsolation::RepeatableRead => Some(Isolation::RepeatableRead),
            TransactionIsolation::Serializable => Some(Isolation::Serializable),
            _ => return Err(sql_error::unsupported()),
        };
        match settings.scope {
            VariableScope::Session => {
                if let Some(value) = settings.deferrable {
                    self.apply_setting(Key::DefaultDeferrable, Some(Setting::Bool(value)), false)?;
                }
                if let Some(isolation) = isolation {
                    self.apply_setting(Key::DefaultIsolation, Some(Setting::Isolation(config_isolation(isolation))), false)?;
                }
                if let Some(read_only) = read_only {
                    self.apply_setting(Key::DefaultReadOnly, Some(Setting::Bool(read_only)), false)?;
                }
            }
            VariableScope::Default if self.active.is_none() => {
                self.next.deferrable = settings.deferrable.or(self.next.deferrable);
                self.next.isolation = isolation.or(self.next.isolation);
                self.next.read_only = read_only.or(self.next.read_only);
            }
            VariableScope::Default => {
                if let Some(value) = settings.deferrable { self.set_deferrable(value)?; }
                return self.set_active_mode(isolation, read_only);
            }
            VariableScope::Global => {
                let mut changes = Vec::new();
                if let Some(isolation) = isolation {
                    changes.push(Change::new(Key::TransactionIsolation, Some(Input::Text(config_isolation(isolation).name().to_owned()))));
                }
                if let Some(read_only) = read_only {
                    changes.push(Change::new(Key::TransactionReadOnly, Some(Input::Text(read_only.to_string()))));
                }
                self.update_global(&changes)?;
            }
        }
        Ok(())
    }

    fn transaction_mode(&self, tx: &Transaction) -> TransactionOverrides {
        TransactionOverrides {
            isolation: Some(tx.isolation()), read_only: Some(tx.top_level_read_only()),
            deferrable: Some(self.settings.boolean(Key::TransactionDeferrable)),
        }
    }

    fn discard_temp(&mut self) -> error::Result<()> {
        self.check_restricted("DISCARD TEMP")?;
        if self.temporary.get().is_none() { return Ok(()); }
        let implicit = self.active.is_none();
        if implicit { self.begin()?; }
        let result = (|| {
            let namespace = self.temporary.get().ok_or_else(sql_error::invalid_row)?;
            let tx = self.active.as_ref().ok_or_else(sql_error::invalid_row)?;
            namespace.record_access();
            // The temporary namespace belongs to this session even after SET
            // ROLE. As at disconnect, the namespace token comes only from it.
            ddl::Ddl::in_transaction(self.instance.catalog()?, self.instance.engine().catalog_transaction(tx))
                .with_relation_use(&self.activity)
                .discard_temporary_contents(namespace)
        })();
        if implicit { self.finish_simple_block(result.is_ok())?; }
        result
    }

    fn begin(&mut self) -> error::Result<()> {
        let deferrable = self.next.deferrable.unwrap_or_else(|| self.settings.boolean(Key::TransactionDeferrable));
        self.active = Some(self.begin_transaction(true)?);
        self.mode_fixed = false;
        self.set_deferrable(deferrable)?;
        Ok(())
    }

    fn begin_transaction(&mut self, explicit: bool) -> error::Result<Transaction> {
        let isolation = self.next_isolation();
        let read_only = self.next.read_only.unwrap_or(self.read_only());
        let deadline = self.timeout(Key::TransactionTimeout).and_then(|timeout| Instant::now().checked_add(timeout));
        let mut tx = self.instance.engine().begin_client_transaction(
            isolation, read_only, deadline, self.client_id, explicit,
        )?;
        if let Some(namespace) = self.temporary.get() {
            namespace.reset_access();
        }
        tx.set_cancellation(self.disconnected.clone());
        tx.set_wait_limits(self.timeout(Key::QueryTimeout), self.timeout(Key::TransactionLockTimeout));
        self.next = TransactionOverrides::default();
        self.deferred = Default::default();
        self.activity.constraints = Default::default();
        Ok(tx)
    }

    fn savepoint(&mut self, command: SavepointCommand<'_>) -> error::Result<()> {
        let instance = self.instance.clone();
        let engine = instance.engine();
        if self.active.is_none() && self.autocommit() {
            return Err(command.outside_transaction());
        }
        let result = match command {
            SavepointCommand::Create(name) => {
                if self.active.is_none() && !self.autocommit() {
                    self.begin()?;
                }
                match self.active.as_ref() {
                    Some(tx) => engine.savepoint_named(tx, name),
                    None => Err(engine::TransactionError::Outcome(error::transaction::Failure::InvalidSavepoint)),
                }
            }
            SavepointCommand::Rollback(name) => self
                .active
                .as_ref()
                .ok_or(engine::TransactionError::Outcome(error::transaction::Failure::InvalidSavepoint))
                .and_then(|tx| engine.rollback_to_named(tx, name)),
            SavepointCommand::Release(name) => self
                .active
                .as_ref()
                .ok_or(engine::TransactionError::Outcome(error::transaction::Failure::InvalidSavepoint))
                .and_then(|tx| engine.release_savepoint_named(tx, name)),
        };
        if matches!(result, Err(engine::TransactionError::Outcome(error::transaction::Failure::InvalidSavepoint))) {
            return Err(command.missing());
        }
        result?;
        if self.active.is_some() {
            match command {
                SavepointCommand::Create(name) => {
                    self.portals.savepoint(name);
                self.deferred.savepoint(name, &self.activity.constraints);
                    self.activity.cursors.get_mut().savepoint(name);
                    self.commands.get_mut().savepoint(name);
                    self.settings.savepoint(name);
                }
                SavepointCommand::Rollback(name) => {
                    self.activity.cursors.get_mut().rollback_to(name);
                    self.commands.get_mut().rollback_to(name);
                    self.portals.restore(name, true);
                self.deferred.rollback_to(name, &self.activity.constraints);
                    self.settings.rollback_to(name);
                }
                SavepointCommand::Release(name) => {
                    self.portals.restore(name, false);
                self.deferred.release(name, &self.activity.constraints);
                    self.activity.cursors.get_mut().release(name);
                    self.commands.get_mut().release(name);
                    self.settings.release(name);
                }
            }
        }
        Ok(())
    }

    fn commit_transaction(&self, tx: &engine::Transaction, settings: &SessionSettings) -> Result<u64, engine::Error> {
        let engine = &self.instance.engine;
        match settings.get(Key::SynchronousCommit) {
            Some(Setting::Text(value)) if value == "off" => engine.commit_grouped(tx),
            _ => engine.commit(tx),
        }
    }

    fn transaction(&mut self, command: TransactionCommand) -> error::Result<()> {
        self.implicit_block = false;
        if let TransactionCommand::Begin(settings) | TransactionCommand::Start(settings) = command {
            if self.active.is_some() {
                return Ok(());
            }
            if let Some(settings) = settings {
                self.set_transaction(settings)?;
            }
            return self.begin();
        }
        if self.active.is_some() && matches!(command, TransactionCommand::Commit) {
            if let Err(error) = self.prepare_held_cursors() {
                self.transaction(TransactionCommand::Rollback)?;
                return Err(error);
            }
        }
        if let Some(tx) = self.active.take() {
            let result = if matches!(command, TransactionCommand::Rollback) {
                self.instance.engine.abort(&tx).map_err(error::Error::from)
            } else {
                self.deferred.validate(self, &self.instance, &tx, self.search_path())
                    .and_then(|actions| self.apply_on_commit(&tx, &actions))
                    .and_then(|keep| {
                        self.commit_transaction(&tx, &self.settings)?;
                        self.delete_rows = keep;
                        Ok(())
                    })
            };
            self.deferred = Default::default();
            self.activity.constraints = Default::default();
            let committed = result.is_ok() && !matches!(command, TransactionCommand::Rollback);
            self.activity.cursors.get_mut().end_transaction(committed);
            self.commands.get_mut().finish(committed);
            self.settings.finish(committed);
            if let Err(error) = result {
                let _ = self.instance.engine.abort(&tx);
                return Err(error);
            }
        }
        Ok(())
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if self.holds_advisory_locks.get() {
            self.instance.engine().advisory_unlock_all(self.client_id);
        }
        if self.backend_activity.is_some() {
            self.instance.backends.remove(self.client_id as i32);
        }
        if let Some(tx) = self.active.take() {
            let _ = self.instance.engine().abort(&tx);
        }
        if let Some(namespace) = self.temporary.get() {
            // On shutdown or a failed commit, startup reclaims the namespace.
            if let Err(error) = self.instance.catalog().and_then(|db| self.instance.discard_temporary(db, namespace)) {
                eprintln!("cannot discard temporary schema {}: {error:?}", namespace.name());
            }
        }
    }
}

// A catalog change can require rebinding only when the statement can
// acquire another snapshot. Nested commands share the caller's transaction.
fn can_rebind_statement(isolation: Isolation, implicit: bool) -> bool {
    match isolation {
        Isolation::ReadCommitted => true,
        Isolation::RepeatableRead => implicit,
        Isolation::Serializable => false,
    }
}

fn transaction_isolation(isolation: ConfigIsolation) -> Isolation {
    match isolation {
        ConfigIsolation::ReadCommitted => Isolation::ReadCommitted,
        ConfigIsolation::RepeatableRead => Isolation::RepeatableRead,
        ConfigIsolation::Serializable => Isolation::Serializable,
    }
}

fn config_isolation(isolation: Isolation) -> ConfigIsolation {
    match isolation {
        Isolation::ReadCommitted => ConfigIsolation::ReadCommitted,
        Isolation::RepeatableRead => ConfigIsolation::RepeatableRead,
        Isolation::Serializable => ConfigIsolation::Serializable,
    }
}

fn sql_value(value: &Setting) -> error::Result<(Oid, ScalarValue)> {
    Ok(match value {

        Setting::Signed(value) => (Oid::INT8, ScalarValue::bigint(*value)),
        Setting::Bool(value) => (Oid::INT8, ScalarValue::bigint(i64::from(*value))),
        Setting::Integer(value) => match i64::try_from(*value) {
            Ok(n) => (Oid::INT8, ScalarValue::bigint(n)),
            Err(_) => (
                Oid::NUMERIC,
                ScalarValue::decimal(values::Decimal::from_integer((*value).into()))
                    .map_err(|_| sql_error::invalid_row())?,
            ),
        },
        Setting::Charset(None) => (Oid::TEXT, ScalarValue::NULL),
        Setting::Text(value) => (Oid::TEXT, system_view::text(value.as_bytes())),
        other => (Oid::TEXT, system_view::text(other.to_string())),
    })
}

fn matches_pattern(name: &[u8], pattern: &[u8], escape: &[u8]) -> error::Result<bool> {
    let escape = match escape {
        [] => None,
        [byte] => Some(*byte),
        _ => return Err(sql_error::unsupported()),
    };
    let mut matched = vec![false; name.len() + 1];
    matched[0] = true;
    let mut pattern = pattern.iter().copied();
    while let Some(byte) = pattern.next() {
        if escape == Some(byte) {
            let literal = pattern.next().unwrap_or(byte);
            for index in (1..=name.len()).rev() {
                matched[index] = matched[index - 1] && literal.eq_ignore_ascii_case(&name[index - 1]);
            }
            matched[0] = false;
        } else if byte == b'%' {
            for index in 1..=name.len() {
                matched[index] |= matched[index - 1];
            }
        } else {
            for index in (1..=name.len()).rev() {
                matched[index] = matched[index - 1] && (byte == b'_' || byte.eq_ignore_ascii_case(&name[index - 1]));
            }
            matched[0] = false;
        }
    }
    Ok(matched[name.len()])
}
