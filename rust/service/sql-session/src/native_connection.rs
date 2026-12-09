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

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use sql_engine::{ParsedStatement, PrepareError, PrepareStatement, StackBounds, Statement, TextStatement, TransactionCommand};

use crate::native_bridge::ffi::{
    NativeConnectionCode as Code, NativeConnectionResult as Reply,
    NativeTextColumn, NativeTextResult, NativeTextRow,
};
use crate::connection_id::ConnectionId;
use crate::native_catalog::{CatalogError, Session, SessionIdentity};
use crate::statement_adapter::{ddl, explain, select, write, QueryError};
use crate::native_session_variables::{SessionDefaults, SessionVariables, VariableError};
use crate::native_transaction::{ActiveTransaction, ExecutionError};

mod session_commands;
mod transactions;
use transactions::{commit_open_connection, SessionStatementHost};

enum CompiledStatement {
    Transaction(TransactionCommand),
    Select(select::Plan),
    Write(Arc<write::MutationPlan>),
}

struct PreparedStatement {
    plan: CompiledStatement,
    parameters: u16,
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
    plan: Arc<write::MutationPlan>,
    parameters: Vec<row_data::Value>,
    deadline: Instant,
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
    warnings: Vec<Diagnostic>,
    statement_insert_id: u64,
    // Drop transaction resources before making the number available again.
    _connection_id: Box<ConnectionId>,
}

pub(crate) struct Diagnostic {
    pub(crate) level: &'static [u8],
    pub(crate) code: u16,
    pub(crate) message: Vec<u8>,
}

pub(crate) const QUERY_INTERRUPTED: i32 = -5065;

/// Delivery callbacks run on the SQL worker within the live statement.
pub trait TextResultSink {
    fn column(&self, column: sql_engine::SelectColumn) -> Option<NativeTextColumn>;
    fn begin(&mut self, fields: &[NativeTextColumn], in_transaction: bool, autocommit: bool,
        deadline: std::time::Instant) -> bool;
    fn rows(&mut self, rows: &[NativeTextRow]) -> bool;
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
            warnings: Vec::new(),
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
        u16::try_from(self.warnings.len()).unwrap_or(u16::MAX)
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
        &mut self, sql: &[u8], timeout_us: u64, ddl_timeout_us: i64, bounds: StackBounds, response_budget: usize,
        out: &mut NativeTextResult,
        sink: &mut impl TextResultSink,
        encoder: &mut impl row_data::RowEncoder<Output = NativeTextRow, Error = ExecutionError>,
        mysql_port: impl Fn() -> u16,
    ) -> StatementReply {
        self.statement_insert_id = 0;
        let timeout = self.variables.timeout(timeout_us);
        match sql_engine::parse_text_with_stack_bounds(sql, bounds) {
            Ok(TextStatement::Transaction(command)) => {
                self.warnings.clear();
                self.transaction_command(command, timeout).into()
            }
            Ok(TextStatement::Sql(parsed)) => self.execute_sql(
                parsed, timeout, ddl_timeout_us, response_budget, out, sink, encoder, mysql_port,
            ),
            Err(_) => {
                self.warnings.clear();
                reply(Code::Syntax).into()
            }
        }
    }

    fn execute_sql(
        &mut self, parsed: ParsedStatement<'_>, timeout: Duration, ddl_timeout_us: i64, response_budget: usize,
        out: &mut NativeTextResult,
        sink: &mut impl TextResultSink,
        encoder: &mut impl row_data::RowEncoder<Output = NativeTextRow, Error = ExecutionError>,
        mysql_port: impl Fn() -> u16,
    ) -> StatementReply {
        let statement = match parsed.classify() {
            Ok(statement) => statement,
            Err(error) => {
                self.warnings.clear();
                return query_error(error).into();
            }
        };
        if !matches!(statement, Statement::Session(sql_engine::SessionCommand::ShowWarnings(_))) {
            self.warnings.clear();
        }
        match statement {
            Statement::Session(command) => self.session_command(command, out, mysql_port).into(),
            Statement::Select { query, explain } => {
                let plan = select::prepare(&self.session, query, false).and_then(|plan| {
                    plan.map_columns(|column| sink.column(column).ok_or(QueryError::Unsupported))
                });
                let plan = match plan {
                    Ok(plan) if explain => {
                        return explain::explain(plan, out).map_or_else(query_error, |_| reply(Code::Ok)).into();
                    }
                    Ok(plan) => plan,
                    Err(error) => return query_error(error).into(),
                };
                let host = SessionStatementHost { session: &self.session, timeout, closed: self.closed.as_deref() };
                run_select(&host, &mut self.transaction, self.variables.autocommit, &plan, &[], response_budget, sink, encoder).into()
            }
            Statement::Ddl { mut command, source } => {
                let engines = match &mut command {
                    sql_engine::DdlStatement::CreateTable(table) => std::mem::take(&mut table.ignored_engines),
                    _ => Vec::new(),
                };
                let request = match ddl::bind(&self.session, command, source) {
                    Ok(request) => request,
                    Err(error) => return query_error(error).into(),
                };
                if let Some(transaction) = self.transaction.take() {
                    if let Err(error) = commit_open_connection(transaction, self.closed.as_deref()) {
                        return execution_error(error).into();
                    }
                }
                if let Some(request) = request {
                    let code = request.execute(&self.session, ddl_timeout_us, self.closed.as_deref(), &mut self.warnings);
                    if code != 0 {
                        return execution_error(ExecutionError::Engine(code)).into();
                    }
                }
                self.warnings.extend(engines.into_iter().map(|name| {
                    let mut message = b"Unknown storage engine '".to_vec();
                    message.extend_from_slice(name);
                    message.push(b'\'');
                    Diagnostic { level: b"Warning", code: 1286, message }
                }));
                reply(Code::Ok).into()
            }
            Statement::Write(source) => {
                let plan = match write::bind(&self.session, source, false) {
                    Ok(plan) => plan,
                    Err(error) => return query_error(error).into(),
                };
                self.run_write(PendingWrite {
                    plan: Arc::new(plan),
                    parameters: Vec::new(),
                    deadline: Instant::now() + timeout,
                })
            }
        }
    }

    pub fn native_prepare(
        &mut self, sql: &[u8], bounds: StackBounds,
        columns: &mut Vec<NativeTextColumn>,
        parameter_types: &mut Vec<Option<sql_types::SqlType>>,
        map_column: impl FnMut(sql_engine::SelectColumn) -> Option<NativeTextColumn>,
    ) -> Reply {
        let parsed = match sql_engine::parse_prepare(sql, bounds) {
            Ok(parsed) => parsed,
            Err(PrepareError::Syntax) => return reply(Code::Syntax),
            Err(PrepareError::Unsupported) => return reply(Code::Unsupported),
            Err(PrepareError::TooManyParameters) => return reply(Code::TooManyStatements),
        };
        let (plan, parameters) = match parsed {
            PrepareStatement::Transaction(command) => (CompiledStatement::Transaction(command), 0),
            PrepareStatement::Sql { statement, parameters } => {
                let result = match statement.classify() {
                    Ok(Statement::Select { query, explain: false }) => select::prepare(&self.session, query, true)
                        .and_then(|plan| {
                            let mut map_column = map_column;
                            plan.map_columns(|column| map_column(column).ok_or(QueryError::Unsupported))
                        }).map(CompiledStatement::Select),
                    Ok(Statement::Write(source)) => write::bind(&self.session, source, true).map(Arc::new).map(CompiledStatement::Write),
                    Ok(_) => Err(QueryError::Unsupported),
                    Err(error) => Err(error),
                };
                match result {
                    Ok(plan) => (plan, parameters),
                    Err(error) => return query_error(error),
                }
            }
        };
        let id = self.next_statement;
        let Some(next) = id.checked_add(1).filter(|_| self.prepared.len() < 16_382) else {
            return reply(Code::TooManyStatements);
        };
        let count = usize::from(parameters);
        *parameter_types = match &plan {
            CompiledStatement::Transaction(_) => Vec::new(),
            CompiledStatement::Select(plan) => {
                columns.clone_from(&plan.columns);
                plan.parameter_types(count)
            }
            CompiledStatement::Write(plan) => plan.parameter_types(count),
        };
        self.next_statement = next;
        self.prepared.insert(id, PreparedStatement { plan, parameters });
        Reply { statement_id: id, count: parameters, ..reply(Code::Ok) }
    }

    pub fn prepared_parameter_count(&self, id: u32) -> Option<u16> {
        self.prepared.get(&id).map(|prepared| prepared.parameters)
    }

    pub fn native_execute_prepared(
        &mut self, id: u32, parameters: Vec<row_data::Value>, budget: usize,
        sink: &mut impl TextResultSink,
        encoder: &mut impl row_data::RowEncoder<Output = NativeTextRow, Error = ExecutionError>,
    ) -> StatementReply {
        let Some(prepared) = self.prepared.get(&id) else {
            return reply(Code::UnknownStatement).into();
        };
        if parameters.len() != usize::from(prepared.parameters) {
            return reply(Code::MalformedExecute).into();
        }
        self.warnings.clear();
        self.statement_insert_id = 0;
        let timeout = self.variables.timeout(60_000_000);
        let host = SessionStatementHost { session: &self.session, timeout, closed: self.closed.as_deref() };
        let autocommit = self.variables.autocommit;
        match &prepared.plan {
            CompiledStatement::Transaction(command) => self.transaction_command(*command, timeout).into(),
            CompiledStatement::Select(plan) => run_select(&host, &mut self.transaction, autocommit, plan, &parameters, budget, sink, encoder).into(),
            CompiledStatement::Write(plan) => self.run_write(PendingWrite {
                plan: Arc::clone(plan),
                parameters,
                deadline: Instant::now() + timeout,
            }),
        }
    }

    pub fn resume_write(&mut self) -> StatementReply {
        let Some(write) = self.pending_write.take() else {
            return reply(Code::Internal).into();
        };
        self.run_write(write)
    }

    fn run_write(&mut self, pending: PendingWrite) -> StatementReply {
        if disconnected(self.closed.as_deref()) {
            return execution_error(ExecutionError::Engine(QUERY_INTERRUPTED)).into();
        }
        let Some(timeout) = pending.deadline.checked_duration_since(Instant::now()) else {
            const OB_ERR_EXCLUSIVE_LOCK_CONFLICT: i32 = -6003;
            return execution_error(ExecutionError::Engine(OB_ERR_EXCLUSIVE_LOCK_CONFLICT)).into();
        };
        let host = SessionStatementHost { session: &self.session, timeout, closed: self.closed.as_deref() };
        let result = sql_engine::run_retryable_statement(
            &host, &mut self.transaction, self.variables.autocommit, |statement| {
                write::execute(&pending.plan, statement, &pending.parameters)
            },
        );
        match result {
            Ok(sql_engine::StatementAttempt::Complete((matched, changed, first_insert_id))) => {
                self.statement_insert_id = first_insert_id;
                Reply { matched_rows: matched, affected_rows: changed, ..reply(Code::Ok) }.into()
            }
            Ok(sql_engine::StatementAttempt::Retry) => {
                self.pending_write = Some(pending);
                StatementReply::RetryWrite
            }
            Err(error) => execution_error(error).into(),
        }
    }

    pub fn native_close_statement(&mut self, id: u32) {
        self.prepared.remove(&id);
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
    Reply { code, engine_error: 0, statement_id: 0, count: 0, affected_rows: 0, matched_rows: 0 }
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

fn query_error(error: QueryError) -> Reply {
    match error {
        QueryError::Syntax => reply(Code::Syntax),
        QueryError::Catalog(error) => query_catalog_error(error),
        QueryError::InvalidArgument => execution_error(ExecutionError::Engine(-4002)),
        QueryError::UnknownColumn => reply(Code::UnknownColumn),
        QueryError::DuplicateIndex => execution_error(ExecutionError::Engine(-5025)),
        QueryError::Unsupported => reply(Code::Unsupported),
        QueryError::Evaluation(error) => execution_error(crate::native_transaction::scalar_error(error)),
    }
}

fn execution_error(error: ExecutionError) -> Reply {
    match error {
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
    plan: &select::Plan, parameters: &[row_data::Value], budget: usize,
    sink: &mut impl TextResultSink,
    encoder: &mut impl row_data::RowEncoder<Output = NativeTextRow, Error = ExecutionError>,
) -> Reply {
    let in_transaction = transaction.is_some() || !autocommit;
    let deadline = std::time::Instant::now() + host.timeout;
    let mut started = false;
    let result = sql_engine::run_statement(host, transaction, autocommit, |statement| {
        select::execute(plan, parameters, statement, budget, encoder, host.closed, |fields, rows| {
            if !started {
                started = sink.begin(fields, in_transaction, autocommit, deadline);
                if !started {
                    return Err(ExecutionError::Engine(QUERY_INTERRUPTED));
                }
            }
            if !sink.rows(&rows) {
                return Err(ExecutionError::Engine(QUERY_INTERRUPTED));
            }
            Ok(())
        })
    });
    match result {
        Ok(()) if !started && !sink.begin(&plan.columns, transaction.is_some(), autocommit, deadline) =>
            execution_error(ExecutionError::Engine(QUERY_INTERRUPTED)),
        Ok(()) => reply(Code::Ok),
        Err(error) => execution_error(error),
    }
}

pub(crate) fn disconnected(closed: Option<&AtomicBool>) -> bool {
    closed.is_some_and(|closed| closed.load(Ordering::Acquire))
}
