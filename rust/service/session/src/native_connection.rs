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
use std::time::Duration;

use parser::{LiteralKind, NodeKind, ParseMode, SqlMode, StackBounds, TransactionCommand};

use crate::native_bridge::ffi::{
    NativeColumnType, NativeConnectionCode as Code, NativeConnectionResult as Reply,
    NativeKeyKind, NativeKeyValue, NativePointParameter, NativePointRow, NativeTextColumn, NativeTextResult, NativeTextRow,
};
use crate::connection_id::ConnectionId;
use crate::native_catalog::{Access, CatalogError, Session, SessionIdentity};
use crate::statement_adapter::{ddl, explain, select, write, QueryError};
use codegen::ProgramError;
use crate::statement_adapter::prepared::{PointSelect, bind_point_select};
use crate::native_session_variables::{SessionDefaults, SessionVariables, VariableError};
use crate::native_transaction::{ActiveTransaction, ExecutionError};

mod session_commands;
mod transactions;
use transactions::{commit_open_connection, SessionStatementHost};

enum PreparedStatement {
    Transaction(TransactionCommand),
    Projection,
    Point {
        plan: PointSelect,
        parameter: NativePointParameter,
    },
}

pub struct NativeConnection {
    session: Session,
    defaults: SessionDefaults,
    variables: SessionVariables,
    transaction: Option<ActiveTransaction>,
    prepared: BTreeMap<u32, PreparedStatement>,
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
    fn column(&self, column: sql::SelectColumn) -> Option<NativeTextColumn>;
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
        encoder: &mut impl executor::RowEncoder<Output = NativeTextRow, Error = ExecutionError>,
        mysql_port: impl Fn() -> u16,
    ) -> Reply {
        self.statement_insert_id = 0;
        let sql = sql[..parser::normalized_sql_length(sql)].trim_ascii();
        let transaction = sql.strip_suffix(b";").unwrap_or(sql).trim_ascii_end();
        let timeout = self.variables.timeout(timeout_us);
        if let Some(reply) = self.transaction_command(parser::transaction_command(transaction), timeout) {
            self.warnings.clear();
            return reply;
        }
        self.execute_sql(sql, timeout, ddl_timeout_us, bounds, response_budget, out, sink, encoder, mysql_port)
    }

    fn execute_sql(
        &mut self, sql: &[u8], timeout: Duration, ddl_timeout_us: i64, bounds: StackBounds, response_budget: usize,
        out: &mut NativeTextResult,
        sink: &mut impl TextResultSink,
        encoder: &mut impl executor::RowEncoder<Output = NativeTextRow, Error = ExecutionError>,
        mysql_port: impl Fn() -> u16,
    ) -> Reply {
        let Ok(parsed) = parser::parse(sql, SqlMode::default(), ParseMode::Sql, bounds) else {
            self.warnings.clear();
            return reply(Code::Syntax);
        };
        let root = parsed.root();
        if let Some(show) = root.show_warnings() {
            *out = self.show_warnings(show);
            return reply(Code::Ok);
        }
        self.warnings.clear();
        if let Some(reply) = self.session_command(root, sql, out, mysql_port) {
            return reply;
        }
        let explained = root.explained_select();
        if root.kind() == NodeKind::Select || explained.is_some() {
            let select = explained.unwrap_or(root);
            let plan = select::prepare(&self.session, select, sql).and_then(|plan| {
                plan.map_columns(|column| sink.column(column).ok_or(QueryError::Unsupported))
            });
            let plan = match plan {
                Ok(plan) if explained.is_some() => {
                    return explain::explain(plan, out).map_or_else(query_error, |_| reply(Code::Ok));
                }
                Ok(plan) => plan,
                Err(error) => return query_error(error),
            };
            let autocommit = self.variables.autocommit;
            let in_transaction = self.transaction.is_some() || !autocommit;
            let deadline = std::time::Instant::now() + timeout;
            let mut started = false;
            let host = SessionStatementHost { session: &self.session, timeout, closed: self.closed.as_deref() };
            let result = sql::run_statement(&host, &mut self.transaction, autocommit, |statement| {
                select::execute(plan, statement, response_budget, encoder, host.closed, |fields, rows| {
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
            return match result {
                Ok(fields) if !started
                    && !sink.begin(&fields, self.transaction.is_some(), autocommit, deadline) =>
                {
                    execution_error(ExecutionError::Engine(QUERY_INTERRUPTED))
                }
                Ok(_) => reply(Code::Ok),
                Err(error) => execution_error(error),
            };
        }
        let ddl = match sql::prepare_ddl(root) {
            Ok(ddl) => ddl,
            Err(error) => return query_error(error),
        };
        if let Some(mut ddl) = ddl {
            let engines = match &mut ddl {
                sql::DdlStatement::CreateTable(table) => std::mem::take(&mut table.ignored_engines),
                _ => Vec::new(),
            };
            let request = match ddl::bind(&self.session, ddl, sql) {
                Ok(request) => request,
                Err(error) => return query_error(error),
            };
            if let Some(transaction) = self.transaction.take() {
                if let Err(error) = commit_open_connection(transaction, self.closed.as_deref()) {
                    return execution_error(error);
                }
            }
            if let Some(request) = request {
                let code = request.execute(&self.session, ddl_timeout_us, self.closed.as_deref(), &mut self.warnings);
                if code != 0 {
                    return execution_error(ExecutionError::Engine(code));
                }
            }
            self.warnings.extend(engines.into_iter().map(|name| {
                let mut message = b"Unknown storage engine '".to_vec();
                message.extend_from_slice(name);
                message.push(b'\'');
                Diagnostic { level: b"Warning", code: 1286, message }
            }));
            return reply(Code::Ok);
        }
        let plan = match write::bind(&self.session, sql, root) {
            Ok(plan) => plan,
            Err(error) => return query_error(error),
        };
        let host = SessionStatementHost { session: &self.session, timeout, closed: self.closed.as_deref() };
        let result = sql::run_statement(&host, &mut self.transaction, self.variables.autocommit, |statement| {
            write::execute(plan, statement)
        });
        result.map_or_else(execution_error, |(matched, changed, first_insert_id)| {
            self.statement_insert_id = first_insert_id;
            Reply { matched_rows: matched, affected_rows: changed, ..reply(Code::Ok) }
        })
    }

    pub fn native_prepare(
        &mut self, sql: &[u8], low: usize, high: usize, columns: &mut Vec<NativeTextColumn>,
    ) -> Reply {
        let transaction = sql.trim_ascii();
        let transaction = parser::transaction_command(transaction.strip_suffix(b";").unwrap_or(transaction).trim_ascii_end());
        if transaction != TransactionCommand::None {
            return self.register_prepared(PreparedStatement::Transaction(transaction), 0);
        }
        let Ok(parsed) = parser::parse(
            sql, SqlMode::default(), ParseMode::Sql, StackBounds { low, high },
        ) else {
            return reply(Code::Syntax);
        };
        let Some(query) = parsed.root().as_query() else {
            return reply(Code::Unsupported);
        };
        let Ok(count) = u16::try_from(parsed.parameters()) else {
            return reply(Code::TooManyStatements);
        };
        let prepared = if query.sources().is_empty() {
            if count == 0 || query.projections().len() != usize::from(count)
                || parsed.named_parameters() || !query.has_only_projection_source_filter()
                || query.projections().any(|p| p.alias().is_some() || p.expression().literal()
                    .is_none_or(|literal| literal.kind != LiteralKind::Placeholder))
            {
                return reply(Code::Unsupported);
            }
            PreparedStatement::Projection
        } else {
            match bind_point_select(&self.session, &parsed) {
                Ok(plan) => {
                    columns.push(plan.wire_column());
                    PreparedStatement::Point { plan, parameter: NativePointParameter::default() }
                }
                Err(error) => return query_error(error),
            }
        };
        self.register_prepared(prepared, count)
    }

    fn register_prepared(&mut self, prepared: PreparedStatement, count: u16) -> Reply {
        let id = self.next_statement;
        let Some(next) = id.checked_add(1).filter(|_| self.prepared.len() < 16_382) else {
            return reply(Code::TooManyStatements);
        };
        self.next_statement = next;
        self.prepared.insert(id, prepared);
        Reply { statement_id: id, count, ..reply(Code::Ok) }
    }

    pub fn execute_prepared_transaction(&mut self, id: u32, tail: &[u8]) -> Option<Reply> {
        let Some(PreparedStatement::Transaction(command)) = self.prepared.get(&id) else {
            return None;
        };
        if !tail.is_empty() {
            return Some(reply(Code::MalformedExecute));
        }
        self.warnings.clear();
        self.statement_insert_id = 0;
        self.transaction_command(*command, self.variables.timeout(60_000_000))
    }

    pub fn native_point_parameter(&self, id: u32, meta: &mut NativePointParameter) -> Reply {
        match self.prepared.get(&id) {
            Some(PreparedStatement::Point { parameter, .. }) => {
                *meta = *parameter;
                reply(Code::Ok)
            }
            Some(PreparedStatement::Projection | PreparedStatement::Transaction(_)) => reply(Code::Unsupported),
            None => reply(Code::UnknownStatement),
        }
    }

    pub fn native_point_select(
        &mut self, id: u32, key: NativeKeyValue, meta: NativePointParameter,
        columns: &mut Vec<NativeTextColumn>, row: &mut NativePointRow,
        encoder: &mut impl executor::RowEncoder<Output = NativePointRow, Error = ExecutionError>,
    ) -> Reply {
        let Some(PreparedStatement::Point { plan, parameter }) = self.prepared.get_mut(&id) else {
            return reply(Code::UnknownStatement);
        };
        *parameter = meta;
        let key = match key.kind {
            NativeKeyKind::Null => None,
            NativeKeyKind::Signed => Some(key.value as i64),
            NativeKeyKind::Unsigned => i64::try_from(key.value).ok(),
            _ => return reply(Code::Internal),
        };
        let key = key.filter(|value| plan.layout.columns[0].data_type != NativeColumnType::Signed32 || i32::try_from(*value).is_ok());
        if let Some(key) = key {
            let host = SessionStatementHost {
                session: &self.session, timeout: self.variables.timeout(60_000_000), closed: self.closed.as_deref(),
            };
            let result = sql::run_statement(&host, &mut self.transaction, self.variables.autocommit, |statement| {
                point_read(statement, plan, key, row, encoder, host.closed)
            });
            if let Err(error) = result {
                return execution_error(error);
            }
        } else if let Err(error) = self.session.catalog().and_then(|mut catalog| {
            catalog.validate(&plan.plan.table, Access::Select)
        }) {
            return query_catalog_error(error);
        }
        columns.push(plan.wire_column());
        reply(Code::Ok)
    }

    pub fn native_close_statement(&mut self, id: u32) {
        self.prepared.remove(&id);
    }

    pub fn native_disconnect(&mut self) -> Reply {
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
        QueryError::Unsupported | QueryError::Program(ProgramError::Unsupported) => reply(Code::Unsupported),
        QueryError::Program(ProgramError::Evaluation(error)) => execution_error(crate::native_transaction::scalar_error(error)),
    }
}

fn execution_error(error: ExecutionError) -> Reply {
    match error {
        ExecutionError::Engine(code) => Reply { engine_error: code, ..reply(Code::Engine) },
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

fn point_read(
    statement: &mut crate::native_transaction::Statement<'_, '_>, plan: &PointSelect,
    key: i64, out: &mut NativePointRow,
    encoder: &mut impl executor::RowEncoder<Output = NativePointRow, Error = ExecutionError>,
    closed: Option<&AtomicBool>,
) -> Result<(), ExecutionError> {
    let mut reader = crate::native_transaction::ReadStatement::for_prepared_point(
        statement, closed, &plan.layout,
    );
    let result = executor::execute_point(&plan.plan, key, &mut reader, encoder)?;
    if let Some(row) = result {
        *out = row;
    }
    Ok(())
}

pub(crate) fn disconnected(closed: Option<&AtomicBool>) -> bool {
    closed.is_some_and(|closed| closed.load(Ordering::Acquire))
}
