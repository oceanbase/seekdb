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

//! Logical state for an authenticated native SQL connection.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use sql_engine::{ParsedStatement, StackBounds, Statement, StatementDeadline, StatementTime, TransactionCommand};

use crate::native_bridge::ffi::{
    NativeConnectionCode as Code, NativeConnectionResult as Reply,
    NativeTextResult,
};
use crate::connection_id::ConnectionId;
use crate::native_catalog::{CatalogError, Session, SessionIdentity};
use crate::statement_adapter::{ddl, explain, select, write, StatementError};
use crate::native_time_zone::StatementTimeZone;
use crate::native_session_variables::{SessionDefaults, SessionVariables, VariableError};
use crate::native_transaction::{ActiveTransaction, ExecutionError, ReadStatement};

mod prepared;
mod session_commands;
use prepared::PreparedStatement;
mod transactions;
use transactions::{commit_open_connection, SessionStatementHost};

#[derive(Clone)]
enum CompiledStatement {
    Transaction(TransactionCommand),
    Query(Arc<select::Plan>),
    Write(Arc<write::CompiledWrite>),
}

pub enum StatementReply {
    Complete(Reply),
    RetryWrite,
}

impl From<Reply> for StatementReply {
    fn from(reply: Reply) -> Self {
        Self::Complete(reply)
    }
}

struct PendingWrite {
    plan: Arc<write::CompiledWrite>,
    parameters: Vec<row_data::Value>,
    deadline: StatementDeadline,
    statement_time: StatementTime,
    time_zone: StatementTimeZone,
    lock_timeout: Option<Duration>,
    lock_wait_deadline: Option<Instant>,
    division_by_zero_is_error: bool,
    assignment_mode: scalar::AssignmentMode,
}

pub struct NativeConnection {
    session: Session,
    defaults: SessionDefaults,
    variables: SessionVariables,
    transaction: Option<ActiveTransaction>,
    prepared: BTreeMap<u32, PreparedStatement>,
    pending_write: Option<PendingWrite>,
    next_statement: u32,
    closed: Option<Arc<AtomicBool>>,
    cancelled: Option<Arc<AtomicBool>>,
    warnings: Diagnostics,
    statement_insert_id: u64,
    // Drop transaction resources before making the number available again.
    _connection_id: Box<ConnectionId>,
}

pub(crate) struct Diagnostic {
    pub(crate) level: &'static [u8],
    pub(crate) code: u16,
    pub(crate) message: Vec<u8>,
}

#[derive(Default)]
struct Diagnostics {
    entries: Vec<Diagnostic>,
    count: u16,
}

impl Diagnostics {
    fn clear(&mut self) {
        self.entries.clear();
        self.count = 0;
    }

    fn push(&mut self, diagnostic: Diagnostic) {
        self.count = self.count.saturating_add(1);
        if self.entries.len() < 64 {
            self.entries.push(diagnostic);
        }
    }

    fn warning(&mut self, warning: scalar::Warning<'_>, plan: Option<&write::CompiledWrite>) {
        use std::fmt::Write;

        match warning {
            scalar::Warning::InvalidUtf8(bytes) => {
                let mut message = String::from("Invalid utf8mb4 character string: '");
                for byte in bytes.iter().take(3) {
                    write!(message, "{byte:02X}").unwrap();
                }
                message.push('\'');
                self.push(Diagnostic { level: b"Warning", code: 1300, message: message.into_bytes() });
            }
            scalar::Warning::Assignment(diagnostic) => {
                if let Some(plan) = plan {
                    let (code, _, message) = assignment_diagnostic(plan, diagnostic, true);
                    self.push(Diagnostic { level: b"Warning", code, message });
                }
            }
        }
    }
}

pub const QUERY_INTERRUPTED: i32 = -5065;
pub(crate) const QUERY_TIMEOUT: i32 = -4012;
const LOCK_WAIT_TIMEOUT: i32 = -6003;

/// A consumer describes the schema before opening the transaction and pulls
/// results on the SQL worker while the statement and its snapshot are live.
pub trait QueryResultSink {
    fn describe(&mut self, columns: &[sql_engine::SelectColumn]) -> bool;
    fn begin(&mut self, in_transaction: bool, autocommit: bool, deadline: Instant) -> bool;
    /// Return whether the result header was sent. Empty queries can defer it
    /// until the transaction completes.
    fn consume(
        &mut self, batches: sql_engine::QueryBatches<'_, ExecutionError>,
        in_transaction: bool, autocommit: bool, deadline: Instant,
        time_zone: Option<&dyn row_data::TimestampTimeZone>,
    ) -> Result<bool, ExecutionError>;
}

impl NativeConnection {
    pub(crate) fn new(
        tenant: u64, connection: Box<ConnectionId>, user: u64, roles: Vec<u64>,
        defaults: SessionDefaults,
    ) -> Self {
        connection.activate();
        Self {
            session: Session::new(SessionIdentity::from_authenticated_user(
                tenant, connection.value(), user, roles,
            ), None),
            defaults,
            variables: defaults.variables(),
            transaction: None,
            prepared: BTreeMap::new(),
            pending_write: None,
            next_statement: 1,
            closed: None,
            cancelled: None,
            warnings: Diagnostics::default(),
            statement_insert_id: 0,
            _connection_id: connection,
        }
    }

    pub fn connection_id(&self) -> u32 {
        self._connection_id.value()
    }

    /// Share the transport's close signal before accepting SQL commands.
    pub fn attach_close_signal(&mut self, closed: Arc<AtomicBool>) {
        self.closed = Some(closed);
    }

    pub fn account_id(&self) -> u64 {
        self.session.account_id()
    }

    pub fn set_query_cancel_signal(&mut self, cancelled: Option<Arc<AtomicBool>>) {
        self.cancelled = cancelled;
    }

    pub fn clear_diagnostics(&mut self) {
        self.warnings.clear();
    }

    pub fn native_autocommit(&self) -> bool {
        self.variables.autocommit
    }

    pub fn native_in_transaction(&self) -> bool {
        self.transaction.is_some()
    }

    pub fn statement_insert_id(&self) -> u64 {
        self.statement_insert_id
    }

    pub fn warning_count(&self) -> u16 {
        self.warnings.count
    }

    pub fn result_charset(&self) -> Option<sql_types::CharacterSet> {
        self.variables.result_charset
    }

    pub fn decode_text_parameter(&self, bytes: &[u8]) -> Result<row_data::Value, Reply> {
        use sql_types::{CharacterSet, CollationCoercibility, TextType};

        let settings = self.variables.compile_settings();
        let Some(collation) = settings.connection_collation else {
            return Ok(row_data::Value::Binary(bytes.into()));
        };
        if settings.client_charset == CharacterSet::Utf8mb4 && std::str::from_utf8(bytes).is_err() {
            return Err(execution_error(ExecutionError::Engine(-5250)));
        }
        Ok(row_data::Value::Text(bytes.into(), TextType::utf8mb4(collation, CollationCoercibility::Coercible)))
    }

    pub fn native_use_database(&mut self, name: &[u8]) -> Reply {
        match self.session.use_database(name) {
            Ok(()) => reply(Code::Ok),
            Err(CatalogError::AccessDenied) => reply(Code::AccessDenied),
            Err(CatalogError::UnknownDatabase | CatalogError::InvalidIdentifier) => {
                reply(Code::UnknownDatabase)
            }
            Err(CatalogError::Engine(error)) => Reply { engine_error: error, ..reply(Code::Engine) },
            Err(_) => reply(Code::CatalogChanged),
        }
    }

    pub fn native_query(
        &mut self, sql: &[u8], timeout_us: u64, ddl_timeout_us: i64, bounds: StackBounds,
        statement_time: StatementTime,
        out: &mut NativeTextResult,
        sink: &mut impl QueryResultSink,
        mysql_port: impl Fn() -> u16,
    ) -> StatementReply {
        self.statement_insert_id = 0;
        let response = match sql_engine::parse_statement(sql, bounds, self.variables.compile_settings()) {
            Ok(parsed) => self.execute_sql(parsed, statement_time, timeout_us, ddl_timeout_us, out, sink, mysql_port),
            Err(_) => {
                self.warnings.clear();
                reply(Code::Syntax).into()
            }
        };
        self.finish_statement(response)
    }

    fn finish_statement(&mut self, response: StatementReply) -> StatementReply {
        if let StatementReply::Complete(reply) = &response {
            self.record_error(reply);
        }
        response
    }

    fn record_error(&mut self, reply: &Reply) {
        let code = match reply.engine_error {
            COLLATION_CONFLICT => 1267,
            -4078 => 1365,
            -4157 => 1690,
            -4219 => 1292,
            -4224 => 1264,
            -5167 => 1406,
            _ => return,
        };
        if !reply.error_message.is_empty() {
            self.warnings.push(Diagnostic { level: b"Error", code, message: reply.error_message.clone() });
        }
    }

    fn execute_sql(
        &mut self, parsed: ParsedStatement<'_>, statement_time: StatementTime, transport_limit_us: u64, ddl_timeout_us: i64,
        out: &mut NativeTextResult,
        sink: &mut impl QueryResultSink,
        mysql_port: impl Fn() -> u16,
    ) -> StatementReply {
        let statement = match parsed.classify() {
            Ok(statement) => statement,
            Err(error) => {
                self.warnings.clear();
                return statement_error(error).into();
            }
        };
        if !matches!(statement, Statement::Session(sql_engine::SessionCommand::ShowWarnings(_))) {
            self.warnings.clear();
        }
        match statement {
            Statement::Session(command) => self.session_command(command, out, mysql_port).into(),
            Statement::Select { query, explain: Some(format) } => {
                let plan = match select::prepare(&self.session, query, false) {
                    Ok(plan) => plan,
                    Err(error) => return statement_error(error).into(),
                };
                explain::explain(&plan, format, out).map_or_else(statement_error, |_| reply(Code::Ok)).into()
            }
            Statement::Ddl { mut command, source } => {
                let control = ddl::PublicationControl {
                    deadline: statement_time.deadline(Duration::from_micros(ddl_timeout_us.max(0) as u64)),
                    closed: self.closed.as_deref(),
                    cancelled: self.cancelled.as_deref(),
                };
                if let Err(error) = control.check() {
                    return execution_error(ExecutionError::Engine(error.code())).into();
                }
                let engines = match &mut command {
                    sql_engine::DdlStatement::CreateTable(table) => std::mem::take(&mut table.ignored_engines),
                    _ => Vec::new(),
                };
                let request = match ddl::bind(&self.session, command, source) {
                    Ok(request) => request,
                    Err(error) => return statement_error(error).into(),
                };
                if let Err(error) = control.check() {
                    return execution_error(ExecutionError::Engine(error.code())).into();
                }
                if let Some(transaction) = self.transaction.take() {
                    if let Err(error) = commit_open_connection(transaction, self.closed.as_deref()) {
                        return execution_error(error).into();
                    }
                }
                if let Some(request) = request {
                    let mut warnings = Vec::new();
                    let code = request.execute(&self.session, control, &mut warnings);
                    for warning in warnings {
                        self.warnings.push(warning);
                    }
                    if code != 0 {
                        return execution_error(ExecutionError::Engine(code)).into();
                    }
                }
                for name in engines {
                    let mut message = b"Unknown storage engine '".to_vec();
                    message.extend_from_slice(name);
                    message.push(b'\'');
                    self.warnings.push(Diagnostic { level: b"Warning", code: 1286, message });
                }
                reply(Code::Ok).into()
            }
            executable => match self.compile_statement(executable, false) {
                Ok(plan) => self.run_compiled(plan, Vec::new(), statement_time, transport_limit_us, sink),
                Err(error) => statement_error(error).into(),
            }
        }
    }

    fn compile_statement(
        &self, statement: Statement<'_>, parameters: bool,
    ) -> Result<CompiledStatement, StatementError> {
        match statement {
            Statement::Transaction(command) => Ok(CompiledStatement::Transaction(command)),
            Statement::Select { query, explain: None } => {
                select::prepare(&self.session, query, parameters).map(Arc::new).map(CompiledStatement::Query)
            }
            Statement::Write(source) => {
                write::bind(&self.session, source, parameters).map(Arc::new).map(CompiledStatement::Write)
            }
            Statement::Select { explain: Some(_), .. } | Statement::Ddl { .. } | Statement::Session(_) => {
                Err(StatementError::Unsupported)
            }
        }
    }

    fn run_compiled(
        &mut self, plan: CompiledStatement, parameters: Vec<row_data::Value>,
        statement_time: StatementTime, transport_limit_us: u64,
        sink: &mut impl QueryResultSink,
    ) -> StatementReply {
        let hint = match &plan {
            CompiledStatement::Query(plan) => plan.timeout_hint_us(),
            CompiledStatement::Write(plan) => plan.timeout_hint_us(),
            CompiledStatement::Transaction(_) => None,
        };
        let deadline = statement_time.deadline(self.variables.timeout(transport_limit_us, hint));
        // Transaction control uses the transaction lifetime. An expired query
        // budget must still allow the client to complete or discard its writes.
        if !matches!(plan, CompiledStatement::Transaction(_)) && Instant::now() >= deadline.instant {
            return execution_error(ExecutionError::Engine(QUERY_TIMEOUT)).into();
        }
        match plan {
            CompiledStatement::Transaction(command) => self.transaction_command(command, self.variables.transaction_timeout()).into(),
            CompiledStatement::Query(plan) => {
                let time_zone = match self.variables.time_zone.resolve() {
                    Ok(zone) => zone,
                    Err(code) => return execution_error(ExecutionError::Engine(code)).into(),
                };
                if !sink.describe(plan.columns()) {
                    return reply(Code::Unsupported).into();
                }
                let host = SessionStatementHost {
                    session: &self.session, transaction_timeout: self.variables.transaction_timeout(),
                    deadline, closed: self.closed.as_deref(),
                    cancelled: self.cancelled.as_deref(),
                };
                let warnings = RefCell::new(&mut self.warnings);
                let warn = |warning: scalar::Warning<'_>| warnings.borrow_mut().warning(warning, None);
                let mut evaluation = statement_time.evaluation(Some(&time_zone));
                evaluation.warning = Some(&warn);
                run_select(&host, &mut self.transaction, self.variables.autocommit, &plan, &parameters, evaluation, sink).into()
            }
            CompiledStatement::Write(plan) => {
                let time_zone = match self.variables.time_zone.resolve() {
                    Ok(zone) => zone,
                    Err(code) => return execution_error(ExecutionError::Engine(code)).into(),
                };
                self.run_write(PendingWrite {
                    plan,
                    parameters,
                    deadline,
                    statement_time,
                    time_zone,
                    lock_timeout: self.variables.lock_timeout(),
                    lock_wait_deadline: None,
                    division_by_zero_is_error: self.variables.compile_settings().sql_mode.division_by_zero_is_error(),
                    assignment_mode: self.variables.compile_settings().sql_mode.assignment_mode(),
                })
            }
        }
    }

    pub fn resume_write(&mut self) -> StatementReply {
        let Some(write) = self.pending_write.take() else {
            return reply(Code::Internal).into();
        };
        let response = self.run_write(write);
        self.finish_statement(response)
    }

    fn run_write(&mut self, mut pending: PendingWrite) -> StatementReply {
        if signaled(self.closed.as_deref()) || signaled(self.cancelled.as_deref()) {
            return execution_error(ExecutionError::Engine(QUERY_INTERRUPTED)).into();
        }
        let (expires, error) = pending.lock_wait_deadline
            .map_or((pending.deadline.instant, QUERY_TIMEOUT), |deadline| (deadline, LOCK_WAIT_TIMEOUT));
        if Instant::now() >= expires {
            return execution_error(ExecutionError::Engine(error)).into();
        }
        let host = SessionStatementHost {
            session: &self.session, transaction_timeout: self.variables.transaction_timeout(),
            deadline: pending.deadline.capped_at(expires), closed: self.closed.as_deref(),
            cancelled: self.cancelled.as_deref(),
        };
        let warnings = RefCell::new(Diagnostics::default());
        let warn = |warning: scalar::Warning<'_>| warnings.borrow_mut().warning(warning, Some(&pending.plan));
        let mut evaluation = pending.statement_time.evaluation(Some(&pending.time_zone));
        evaluation.warning = Some(&warn);
        evaluation.division_by_zero_is_error = pending.division_by_zero_is_error;
        evaluation.assignment_mode = pending.assignment_mode;
        let result = sql_engine::run_retryable_statement(
            &host, &mut self.transaction, self.variables.autocommit, |statement| {
                let control = statement.exec_context(host.deadline, host.closed, host.cancelled);
                write::execute(&pending.plan, statement, &pending.parameters, evaluation, control)
            },
        );
        match result {
            Ok(sql_engine::StatementAttempt::Complete((matched, changed, first_insert_id))) => {
                self.warnings = warnings.into_inner();
                self.statement_insert_id = first_insert_id;
                Reply { matched_rows: matched, affected_rows: changed, ..reply(Code::Ok) }.into()
            }
            Ok(sql_engine::StatementAttempt::Retry) => {
                let now = Instant::now();
                let expires = *pending.lock_wait_deadline.get_or_insert_with(|| {
                    pending.lock_timeout.and_then(|limit| now.checked_add(limit))
                        .map_or(pending.deadline.instant, |lock| pending.deadline.instant.min(lock))
                });
                if now >= expires {
                    return execution_error(ExecutionError::Engine(LOCK_WAIT_TIMEOUT)).into();
                }
                self.pending_write = Some(pending);
                StatementReply::RetryWrite
            }
            Err(ExecutionError::Engine(QUERY_TIMEOUT)) if pending.lock_wait_deadline.is_some() => {
                execution_error(ExecutionError::Engine(LOCK_WAIT_TIMEOUT)).into()
            }
            Err(error) => {
                self.warnings = warnings.into_inner();
                if let ExecutionError::Assignment(diagnostic) = error {
                    let (_, engine_error, error_message) = assignment_diagnostic(&pending.plan, diagnostic, false);
                    return Reply { engine_error, error_message, ..reply(Code::Engine) }.into();
                }
                execution_error(error).into()
            }
        }
    }



    pub fn native_disconnect(&mut self) -> Reply {
        self.pending_write = None;
        self.prepared.clear();
        match self.transaction.take() {
            Some(transaction) => finish(transaction.rollback()),
            None => reply(Code::Ok),
        }
    }
}

pub(crate) fn reply(code: Code) -> Reply {
    Reply { code, engine_error: 0, error_message: Vec::new(), statement_id: 0, count: 0, affected_rows: 0, matched_rows: 0 }
}

fn finish(result: Result<(), ExecutionError>) -> Reply {
    result.map_or_else(execution_error, |_| reply(Code::Ok))
}

fn variable_error(error: VariableError) -> Reply {
    let engine_error = match error {
        VariableError::Unsupported => return reply(Code::Unsupported),
        VariableError::Unknown => -5044,
        VariableError::Invalid => -5145,
        VariableError::Engine(code) => code,
    };
    Reply { engine_error, ..reply(Code::Engine) }
}

const COLLATION_CONFLICT: i32 = -5177;

fn statement_error(error: StatementError) -> Reply {
    match error {
        StatementError::Syntax => reply(Code::Syntax),
        StatementError::Catalog(error) => query_catalog_error(error),
        StatementError::InvalidArgument => execution_error(ExecutionError::Engine(-4002)),
        StatementError::CollationConflict(left, right) => Reply {
            engine_error: COLLATION_CONFLICT,
            error_message: format!(
                "Illegal mix of collations ({},EXPLICIT), ({},EXPLICIT)",
                left.sql_name(),
                right.sql_name(),
            ).into_bytes(),
            ..reply(Code::Engine)
        },
        StatementError::NoDatabase => reply(Code::NoDatabase),
        StatementError::UnknownColumn => reply(Code::UnknownColumn),
        StatementError::DuplicateIndex => execution_error(ExecutionError::Engine(-5025)),
        StatementError::Unsupported => reply(Code::Unsupported),
        StatementError::Evaluation(error) => execution_error(crate::native_transaction::scalar_error(error)),
    }
}

fn assignment_diagnostic(
    plan: &write::CompiledWrite, diagnostic: scalar::AssignmentDiagnostic, warning: bool,
) -> (u16, i32, Vec<u8>) {
    use scalar::AssignmentIssue;

    let scalar::AssignmentSite { column, row } = diagnostic.site;
    let name = String::from_utf8_lossy(plan.column_name(column).unwrap_or_default());
    let (code, engine, message) = match diagnostic.issue {
        AssignmentIssue::OutOfRange => (1264, -4224, format!("Out of range value for column '{name}' at row {row}")),
        AssignmentIssue::TooLong if warning => {
            let (database, table) = plan.table.names();
            let qualified = [String::from_utf8_lossy(database), String::from_utf8_lossy(table), name]
                .map(|identifier| format!("\"{}\"", identifier.replace('"', "\"\"")))
                .join(".");
            (1265, -4249, format!("Data truncated for column '{qualified}' at row {row}"))
        }
        AssignmentIssue::TooLong => (1406, -5167, format!("Data too long for column '{name}' at row {row}")),
        AssignmentIssue::InvalidDateTime => (1292, -4219, format!("Incorrect datetime value for column '{name}' at row {row}")),
    };
    (code, engine, message.into_bytes())
}

fn execution_error(error: ExecutionError) -> Reply {
    match error {
        ExecutionError::Engine(-4078) => Reply {
            engine_error: -4078, error_message: b"Divided by zero".to_vec(), ..reply(Code::Engine)
        },
        ExecutionError::ArithmeticOverflow(error) => {
            let error_message = scalar::overflow_details(error).map_or_else(
                || b"value is out of range".to_vec(),
                |(ty, expression)| format!("{ty} value is out of range in '{expression}'").into_bytes(),
            );
            Reply { engine_error: -4157, error_message, ..reply(Code::Engine) }
        }
        ExecutionError::Engine(code) => Reply { engine_error: code, ..reply(Code::Engine) },
        ExecutionError::WriteConflict => reply(Code::WriteConflict),
        ExecutionError::ResultTooLarge => reply(Code::ResultTooLarge),
        ExecutionError::Catalog(error) => query_catalog_error(error),
        _ => reply(Code::Internal),
    }
}

pub(crate) fn query_catalog_error(error: CatalogError) -> Reply {
    match error {
        CatalogError::NoDatabase => reply(Code::NoDatabase),
        CatalogError::UnknownDatabase => reply(Code::UnknownDatabase),
        CatalogError::UnknownTable => reply(Code::UnknownTable),
        CatalogError::AccessDenied => reply(Code::TableAccessDenied),
        CatalogError::UnsupportedTable => reply(Code::Unsupported),
        CatalogError::Engine(code) => Reply { engine_error: code, ..reply(Code::Engine) },
        _ => reply(Code::CatalogChanged),
    }
}

fn run_select(
    host: &SessionStatementHost<'_>, transaction: &mut Option<ActiveTransaction>, autocommit: bool,
    plan: &select::Plan, parameters: &[row_data::Value], eval: scalar::EvalContext<'_>,
    sink: &mut impl QueryResultSink,
) -> Reply {
    let in_transaction = transaction.is_some() || !autocommit;
    let mut deadline = host.deadline.instant;
    let mut started = false;
    let result = sql_engine::run_statement(host, transaction, autocommit, |statement| {
        let control = statement.exec_context(host.deadline, host.closed, host.cancelled);
        deadline = control.deadline().unwrap_or(deadline);
        let reader = ReadStatement::new(statement);
        plan.execute(parameters, &reader, control, eval, |batches| {
            started = sink.consume(batches, in_transaction, autocommit, deadline, eval.time_zone)?;
            Ok(())
        })
    });
    match result {
        Ok(()) if !started && !sink.begin(transaction.is_some(), autocommit, deadline) =>
            execution_error(ExecutionError::Engine(QUERY_INTERRUPTED)),
        Ok(()) => reply(Code::Ok),
        Err(error) => execution_error(error),
    }
}

pub(crate) fn signaled(signal: Option<&AtomicBool>) -> bool {
    signal.is_some_and(|signal| signal.load(Ordering::Acquire))
}
