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

use sql_parser::{LiteralKind, NodeKind, ParseMode, SqlMode, StackBounds, TransactionCommand};

use crate::native_bridge::ffi::{
    NativeColumnType, NativeConnectionCode as Code, NativeConnectionResult as Reply,
    NativeKeyKind, NativeKeyValue, NativePointColumn, NativePointParameter, NativePointRow, NativeTextResult,
};
use crate::connection_id::ConnectionId;
use crate::native_catalog::{Access, CatalogError, Session, SessionIdentity};
use crate::native_ddl;
use crate::native_mutation;
use crate::native_program::ProgramError;
use crate::native_query::{self, QueryError};
use crate::native_select::{PointBindError, PointSelect, bind_point_select};
use crate::native_session_variables::{SessionDefaults, SessionVariables, VariableError};
use crate::native_transaction::{ActiveTransaction, ExecutionError};

enum PreparedStatement {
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
    // Drop transaction resources before making the number available again.
    _connection_id: Box<ConnectionId>,
}

pub(crate) const QUERY_INTERRUPTED: i32 = -5065;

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
        &mut self, sql: &[u8], timeout_us: u64, low: usize, high: usize, response_budget: usize,
        out: &mut NativeTextResult,
    ) -> Reply {
        let sql = sql[..sql_parser::normalized_sql_length(sql)].trim_ascii();
        let transaction = sql.strip_suffix(b";").unwrap_or(sql).trim_ascii_end();
        let timeout = self.variables.timeout(timeout_us);
        match sql_parser::transaction_command(transaction) {
            TransactionCommand::Begin => {
                if let Some(transaction) = self.transaction.take() {
                    if let Err(error) = commit_open_connection(transaction, self.closed.as_deref()) {
                        return execution_error(error);
                    }
                }
                match ActiveTransaction::begin(&self.session, timeout) {
                    Ok(transaction) => {
                        self.transaction = Some(transaction);
                        reply(Code::Ok)
                    }
                    Err(error) => execution_error(error),
                }
            }
            TransactionCommand::Commit => match self.transaction.take() {
                Some(transaction) => finish(commit_open_connection(transaction, self.closed.as_deref())),
                None => reply(Code::Ok),
            },
            TransactionCommand::Rollback => match self.transaction.take() {
                Some(transaction) => finish(transaction.rollback()),
                None => reply(Code::Ok),
            },
            _ => self.execute_sql(sql, timeout, StackBounds { low, high }, response_budget, out),
        }
    }

    fn execute_sql(
        &mut self, sql: &[u8], timeout: Duration, bounds: StackBounds, response_budget: usize,
        out: &mut NativeTextResult,
    ) -> Reply {
        let Ok(parsed) = sql_parser::parse(sql, SqlMode::default(), ParseMode::Sql, bounds) else {
            return reply(Code::Syntax);
        };
        let root = parsed.root();
        if let Some((charset, collation)) = sql_parser::set_names(root) {
            // Admission pins the native connection's UTF-8 profile. Only a
            // declaration of that same profile is supported here.
            return if charset.eq_ignore_ascii_case(b"utf8mb4")
                && collation.is_none_or(|name| name.eq_ignore_ascii_case(b"utf8mb4_general_ci"))
            {
                reply(Code::Ok)
            } else {
                reply(Code::Unsupported)
            };
        }
        if root.kind() == NodeKind::VariableSet {
            let next = match self.variables.change(root, self.defaults) {
                Ok(next) => next,
                Err(error) => return variable_error(error),
            };
            if !self.variables.autocommit && next.autocommit {
                if let Some(transaction) = self.transaction.take() {
                    if let Err(error) = commit_open_connection(transaction, self.closed.as_deref()) {
                        return execution_error(error);
                    }
                }
            }
            self.variables = next;
            return reply(Code::Ok);
        }
        if let Some(result) = self.variables.project(root, sql) {
            return match result {
                Ok(result) => {
                    *out = result;
                    reply(Code::Ok)
                }
                Err(error) => variable_error(error),
            };
        }
        let explained = root.explained_select();
        if root.kind() == NodeKind::Select || explained.is_some() {
            let select = explained.unwrap_or(root);
            enum Plan {
                Table(native_query::ReadPlan),
                Join(crate::native_join::JoinPlan),
            }
            let joined = select.as_query().is_some_and(|query| {
                matches!(query.sources(), [source] if source.as_joined_table().is_some())
            });
            let plan = if joined {
                if explained.is_some() { return reply(Code::Unsupported); }
                crate::native_join::bind(&self.session, select, sql).map(Plan::Join)
            } else {
                native_query::bind(&self.session, select, sql).map(Plan::Table)
            };
            let plan = match plan {
                Ok(Plan::Table(plan)) if explained.is_some() => {
                    plan.explain(out);
                    return reply(Code::Ok);
                }
                Ok(plan) => plan,
                Err(error) => return query_error(error),
            };
            return finish(with_transaction(&self.session, &mut self.transaction, self.variables.autocommit, timeout,
                self.closed.as_deref(), |transaction| {
                let mut statement = transaction.statement(&self.session)?;
                let closed = self.closed.as_deref();
                let result = match plan {
                    Plan::Table(plan) => plan.execute(&mut statement, response_budget, out, closed),
                    Plan::Join(plan) => plan.execute(&mut statement, response_budget, closed, out),
                };
                result.and(statement.finish())
            }));
        }
        if matches!(root.kind(), NodeKind::CreateTable | NodeKind::CreateIndex) {
            let bound = if root.kind() == NodeKind::CreateTable { native_ddl::bind_create(&self.session, root, sql) }
                else { native_ddl::bind_create_index(&self.session, root, sql) };
            let request = match bound {
                Ok(request) => request,
                Err(error) => return query_error(error),
            };
            if let Some(transaction) = self.transaction.take() {
                if let Err(error) = commit_open_connection(transaction, self.closed.as_deref()) {
                    return execution_error(error);
                }
            }
            let Some(request) = request else { return reply(Code::Ok); };
            let code = native_ddl::publish_native_table(&request, self.closed.as_deref());
            return if code == 0 { reply(Code::Ok) }
                else { execution_error(ExecutionError::Engine(code)) };
        }
        let plan = match native_mutation::bind(&self.session, sql, root) {
            Ok(plan) => plan,
            Err(error) => return query_error(error),
        };
        let result = with_transaction(&self.session, &mut self.transaction, self.variables.autocommit,
            timeout, self.closed.as_deref(), |transaction| {
            let mut statement = transaction.statement(&self.session)?;
            let result = plan.execute(&mut statement);
            let finish = statement.finish();
            result.and_then(|counts| finish.map(|()| counts))
        });
        result.map_or_else(execution_error, |(matched, changed)| Reply {
            matched_rows: matched, affected_rows: changed, ..reply(Code::Ok)
        })
    }

    pub fn native_prepare(
        &mut self, sql: &[u8], low: usize, high: usize, columns: &mut Vec<NativePointColumn>,
    ) -> Reply {
        let Ok(parsed) = sql_parser::parse(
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
        let id = self.next_statement;
        let Some(next) = id.checked_add(1).filter(|_| self.prepared.len() < 16_382) else {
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
                    columns.push(plan.column.clone());
                    PreparedStatement::Point { plan, parameter: NativePointParameter::default() }
                }
                Err(PointBindError::Catalog(error)) => return query_catalog_error(error),
                Err(PointBindError::UnknownColumn) => return reply(Code::UnknownColumn),
                Err(PointBindError::Unsupported) => return reply(Code::Unsupported),
            }
        };
        self.next_statement = next;
        self.prepared.insert(id, prepared);
        Reply { statement_id: id, count, ..reply(Code::Ok) }
    }

    pub fn native_point_parameter(&self, id: u32, meta: &mut NativePointParameter) -> Reply {
        match self.prepared.get(&id) {
            Some(PreparedStatement::Point { parameter, .. }) => {
                *meta = *parameter;
                reply(Code::Ok)
            }
            Some(PreparedStatement::Projection) => reply(Code::Unsupported),
            None => reply(Code::UnknownStatement),
        }
    }

    pub fn native_point_select(
        &mut self, id: u32, key: NativeKeyValue, meta: NativePointParameter,
        columns: &mut Vec<NativePointColumn>, row: &mut NativePointRow,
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
            let result = with_transaction(&self.session, &mut self.transaction, self.variables.autocommit,
                self.variables.timeout(60_000_000), self.closed.as_deref(),
                |transaction| point_read(&self.session, transaction, plan, key, row));
            if let Err(error) = result {
                return execution_error(error);
            }
        } else if let Err(error) = self.session.catalog().and_then(|mut catalog| {
            catalog.validate(&plan.table, Access::Select)
        }) {
            return query_catalog_error(error);
        }
        columns.push(plan.column.clone());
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
    };
    Reply { engine_error, ..reply(Code::Engine) }
}

fn query_error(error: QueryError) -> Reply {
    match error {
        QueryError::Catalog(error) => query_catalog_error(error),
        QueryError::UnknownColumn => reply(Code::UnknownColumn),
        QueryError::Unsupported | QueryError::Program(ProgramError::Unsupported) => reply(Code::Unsupported),
        QueryError::Program(ProgramError::Evaluation(error)) => execution_error(native_query::scalar_error(error)),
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
    session: &Session, transaction: &mut ActiveTransaction, plan: &PointSelect,
    key: i64, out: &mut NativePointRow,
) -> Result<(), ExecutionError> {
    let mut statement = transaction.statement(session)?;
    let result = statement.get_bound(&plan.table, &plan.layout, key).map(|row| {
        if let Some(row) = row {
            out.found = true;
            if let Some(payload) = row.payload() {
                out.payload.extend_from_slice(payload);
            } else {
                out.is_null = true;
            }
        }
    });
    result.and(statement.finish())
}

fn with_transaction<T>(
    session: &Session, active: &mut Option<ActiveTransaction>, autocommit: bool, timeout: Duration,
    closed: Option<&AtomicBool>,
    operation: impl FnOnce(&mut ActiveTransaction) -> Result<T, ExecutionError>,
) -> Result<T, ExecutionError> {
    if let Some(transaction) = active {
        return operation(transaction);
    }
    let mut transaction = ActiveTransaction::begin(session, timeout)?;
    if !autocommit {
        return operation(active.insert(transaction));
    }
    let result = operation(&mut transaction)?;
    commit_open_connection(transaction, closed)?;
    Ok(result)
}

fn commit_open_connection(
    transaction: ActiveTransaction, closed: Option<&AtomicBool>,
) -> Result<(), ExecutionError> {
    if disconnected(closed) {
        transaction.rollback()?;
        return Err(ExecutionError::Engine(QUERY_INTERRUPTED));
    }
    transaction.commit()
}

pub(crate) fn disconnected(closed: Option<&AtomicBool>) -> bool {
    closed.is_some_and(|closed| closed.load(Ordering::Acquire))
}
