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

use crate::rows::{table_name, Access, Table, TableLayout};
use variables::instance::{Config, Input};
use variables::{Decimal, Key, Isolation as ConfigIsolation, SessionSettings, Value as Setting};
use row_data::Value;
use std::cell::RefCell;
use native_catalog::Catalog;
use crate::{RowStore, PointRead, system_view};
use crate::rows::RelationDependency;
mod ddl;
mod relation_ddl;
#[cfg(test)]
mod tests;
use std::time::Instant;
use std::{collections::HashMap, io, num::NonZeroUsize, sync::Arc};

use relation_ddl::RowRewrite;
use crate::{
    DdlStatement, SavepointCommand, SessionCommand, Statement,
    TransactionAccess, TransactionCommand, TransactionIsolation, TransactionSetting, TableReference,
    SessionValue, VariableAssignment, VariableProjection, VariableScope, VariableValue,
};
use engine::{Isolation, ScanRange, Transaction};

use crate::settings_view;
use crate::postgres_catalog;
use crate::postgres_ddl;

mod role;
mod column_attribute;
mod checks;
mod change_column;
mod record_block;
pub(crate) mod view;
mod inheritance;
mod point_reads;
mod ctas;
mod domain;
mod sql_function;
pub(crate) mod partition;
mod postgres_do;
mod composite_update;
mod alter_type;
mod write;

use point_reads::PointReads;

#[derive(Debug, Clone)]
pub(crate) enum QueryError {
    Syntax,
    InvalidParameters,
    ChangedResultType,
    FailedTransaction,
    TooManyParameters,
    Unsupported,
    Storage(Arc<engine::Error>),
    Catalog(Arc<native_catalog::Error>),
    ChangedRelation,
    UnknownColumn,
    DuplicateColumn,
    Tablet(Arc<engine::TabletError>),
    InvalidRow,
    RowTooLarge,
    UnknownTable,
    UnknownVariable,
    Configuration(Arc<io::Error>),
    ActiveTransaction,
    Output(Arc<io::Error>),
    Evaluation(scalar::Error),
    StatementTimeout,
    TransactionTimeout,
    Transaction(engine::TransactionError),
    RowConflict(Option<engine::LockRelease>),
    Semantic {
        code: &'static str,
        message: String,
        detail: Option<String>,
        hint: Option<String>,
        position: Option<usize>,
        context: Option<String>,
    },
}

impl From<engine::TransactionError> for QueryError {
    fn from(error: engine::TransactionError) -> Self {
        Self::Transaction(error)
    }
}

impl QueryError {
    pub(crate) fn semantic(code: &'static str, message: impl Into<String>) -> Self {
        Self::Semantic { code, message: message.into(), detail: None, hint: None, position: None, context: None }
    }

    pub(crate) fn positioned(mut self, position: usize) -> Self {
        if let Self::Semantic { position: slot, .. } = &mut self {
            *slot = Some(position);
        }
        self
    }

    pub(crate) fn detailed(mut self, detail: impl Into<String>) -> Self {
        if let Self::Semantic { detail: slot, .. } = &mut self {
            *slot = Some(detail.into());
        }
        self
    }

    pub(crate) fn hinted(mut self, hint: impl Into<String>) -> Self {
        if let Self::Semantic { hint: slot, .. } = &mut self {
            *slot = Some(hint.into());
        }
        self
    }

    pub(crate) fn contextual(mut self, context: impl Into<String>) -> Self {
        if let Self::Semantic { context: slot, .. } = &mut self {
            *slot = Some(context.into());
        }
        self
    }
}

impl From<scalar::Error> for QueryError {
    fn from(error: scalar::Error) -> Self {
        Self::Evaluation(error)
    }
}

impl From<executor::ReadInterruption> for QueryError {
    fn from(error: executor::ReadInterruption) -> Self {
        match error {
            executor::ReadInterruption::TimedOut => Self::StatementTimeout,
            executor::ReadInterruption::TransactionTimedOut => Self::TransactionTimeout,
            _ => Self::Evaluation(scalar::Error::Interrupted(error)),
        }
    }
}

impl From<executor::MemoryLimit> for QueryError {
    fn from(_: executor::MemoryLimit) -> Self {
        Self::RowTooLarge
    }
}

pub enum Reply {
    Command(&'static str, Option<u64>),
    Rows,
}

pub(crate) type QueryRows = SettingsResult;
pub(crate) type SettingsResult = (Vec<crate::SelectColumn>, Vec<Vec<Value>>);

impl From<io::Error> for QueryError {
    fn from(error: io::Error) -> Self {
        Self::Output(Arc::new(error))
    }
}

impl QueryError {
    pub(crate) fn storage(error: engine::Error) -> Self {
        match error {
            engine::Error::Transaction(error) => Self::Transaction(error),
            engine::Error::Tablet(error) => Self::tablet(error),
            error => Self::Storage(Arc::new(error)),
        }
    }
    pub(crate) fn catalog(error: native_catalog::Error) -> Self {
        match error {
            native_catalog::Error::RowConflict(release) => Self::RowConflict(release),
            native_catalog::Error::Storage(e) => Self::storage(e),
            native_catalog::Error::Transaction(error) => Self::Transaction(error),
            native_catalog::Error::Tablet(error) => Self::tablet(error),
            error => Self::Catalog(Arc::new(error)),
        }
    }

    pub(crate) fn tablet(error: engine::TabletError) -> Self {
        match error {
            engine::TabletError::Transaction(error) => Self::Transaction(error),
            error => Self::Tablet(Arc::new(error)),
        }
    }

    pub(crate) fn plan(error: crate::StatementError<Self>) -> Self {
        match error {
            crate::StatementError::Catalog(error) => error,
            crate::StatementError::Evaluation(error) => Self::Evaluation(error),
            crate::StatementError::UnknownColumn => Self::UnknownColumn,
            crate::StatementError::Syntax => Self::Syntax,
            _ => Self::Unsupported,
        }
    }

}

#[derive(Clone)]
pub struct PreparedMetadata {
    dependencies: Vec<RelationDependency>,
    pub database: String,
    pub parameters: Vec<Option<sql_types::SqlType>>,
    pub columns: Vec<crate::SelectColumn>,
}

fn validate_table_declaration(table: &crate::ddl::CreateTable<'_>) -> Result<(), QueryError> {
    use parser::NodeKind;
    if let Some(expr) = table.invalid_default() {
        let (code, message) = match expr.kind() {
            NodeKind::Column => ("42703", "cannot use column reference in DEFAULT expression"),
            NodeKind::Select => ("0A000", "cannot use subquery in DEFAULT expression"),
            NodeKind::Function => ("0A000", "set-returning functions are not allowed in DEFAULT expressions"),
            NodeKind::WindowFunction => ("42P20", "window functions are not allowed in DEFAULT expressions"),
            _ => ("0A000", "aggregate functions are not allowed in DEFAULT expressions"),
        };
        return Err(QueryError::semantic(code, message).positioned(expr.span().start + 1));
    }
    for option in table.options {
        if option.kind() == NodeKind::LegacyOids {
            return Err(QueryError::semantic("42601", "syntax error at or near \"OIDS\"")
                .positioned(option.span().start + 1));
        }
        if table.is_partitioned() && option.kind() == NodeKind::StorageParameters {
            return Err(QueryError::semantic("0A000", "cannot specify storage parameters for a partitioned table")
                .hinted("Specify storage parameters for its leaf partitions instead."));
        }
        for (name, value) in option.storage_parameters() {
            if name.as_text() != b"oids" {
                return Err(QueryError::semantic("42704", format!("unrecognized parameter {:?}", String::from_utf8_lossy(name.as_text()))));
            }
            if !value.is_some_and(parser::Node::is_false_literal) {
                return Err(QueryError::semantic("0A000", "tables declared WITH OIDS are not supported"));
            }
        }
    }
    Ok(())
}

fn parse(source: &[u8], settings: crate::CompileSettings) -> Result<crate::ParsedStatement<'_>, QueryError> {
    crate::parse_statement(
        source,
        crate::StackBounds { low: 0, high: usize::MAX },
        settings,
    ).map_err(|_| QueryError::Syntax)
}

type ReadPlan = crate::CompiledQuery<Table, engine::TabletId>;

enum ReadExecution {
    Ordinary(ReadPlan, Vec<Value>),
    Point(Arc<ReadPlan>, Value),
}

impl ReadExecution {
    fn parts(&self) -> (&ReadPlan, &[Value]) {
        match self {
            Self::Ordinary(plan, values) => (plan, values),
            Self::Point(plan, value) => (plan, std::slice::from_ref(value)),
        }
    }
}

fn compile_read(access: &Access<'_>, query: crate::QuerySource<'_>, parameters: bool)
    -> Result<ReadPlan, QueryError>
{
    crate::prepare_select(access.database, query, parameters, || Ok(Access { dependencies: access.dependencies,
        instance: access.instance,
        snapshot: access.snapshot.clone(),
        database: access.database,
    })).map_err(QueryError::plan)
}

fn compile_write(access: &Access<'_>, source: crate::WriteSource<'_>, parameters: bool)
    -> Result<crate::CompiledWrite<Table>, QueryError>
{
    crate::prepare_write(source, parameters, |table, kind| {
        access.write_table(table, kind).map_err(crate::StatementError::Catalog)
    }).map_err(QueryError::plan)
}

pub struct Session {
    instance: RowStore,
    disconnected: Box<dyn Fn() -> bool + Send + Sync>,
    client_id: u32,
    database: String,
    started: bool,
    config: Arc<Config>,
    active: Option<Transaction>,
    explicit_block: bool,
    settings: SessionSettings,
    next: TransactionOverrides,
    point_reads: PointReads,
    prepared_sql: HashMap<String, String>,
    functions: HashMap<String, postgres_ddl::Function>,
    trigger_commands: HashMap<String, (Vec<u8>, usize)>,
    catalog: postgres_catalog::State,
    current_role: Option<String>,
    message_level: &'static str,
    control_before: Option<(Option<String>, &'static str)>,
    notices: Vec<String>,
}

#[derive(Clone, Copy, Default)]
struct TransactionOverrides {
    isolation: Option<Isolation>,
    read_only: Option<bool>,
}

impl RowStore {
    pub fn database_exists(&self, database: &str) -> Result<bool, crate::QueryError> {
        self.has_database(database).map_err(crate::QueryError::report)
    }

    fn has_database(&self, database: &str) -> Result<bool, QueryError> {
        let snapshot = self.engine().snapshot(None).map_err(QueryError::Transaction)?;
        Catalog::new(self.engine())
            .database_exists(&snapshot, database)
            .map_err(QueryError::catalog)
    }
}

impl Session {
    pub fn new(
        instance: RowStore,
        config: Arc<Config>,
        disconnected: impl Fn() -> bool + Send + Sync + 'static,
        client_id: u32,
    ) -> Self {
        let snapshot = config.snapshot();
        Self {
            instance,
            disconnected: Box::new(disconnected),
            client_id,
            database: native_catalog::DEFAULT_DATABASE.to_owned(),
            started: false,
            config,
            active: None,
            explicit_block: false,
            settings: SessionSettings::inherit(Arc::clone(&snapshot.effective)),
            next: TransactionOverrides::default(),
            point_reads: PointReads::default(),
            prepared_sql: HashMap::new(),
            functions: HashMap::new(),
            trigger_commands: HashMap::new(),
            catalog: postgres_catalog::State::default(),
            current_role: None,
            message_level: "notice",
            control_before: None,
            notices: Vec::new(),
        }
    }

    pub fn start(&mut self, database: Option<&str>) -> Result<(), crate::QueryError> {
        if !self.started {
            if let Some(database) = database {
                self.select_database(database.as_bytes()).map_err(crate::QueryError::report)?;
            }
            self.started = true;
        }
        Ok(())
    }

    fn select_database(&mut self, database: &[u8]) -> Result<(), QueryError> {
        let database = std::str::from_utf8(database).map_err(|_| QueryError::Syntax)?;
        if !self.instance.has_database(database)? {
            return Err(QueryError::catalog(native_catalog::Error::DatabaseNotFound));
        }
        self.database = database.to_owned();
        Ok(())
    }

    fn compile_settings(&self) -> crate::CompileSettings {
        crate::CompileSettings::postgres()
    }

    pub fn rolls_back_to_savepoint(&self, sql: &[u8]) -> bool {
        parse(sql, self.compile_settings()).is_ok_and(|statement| {
            matches!(statement.classify::<QueryError>(),
                Ok(Statement::Session(SessionCommand::Savepoint(SavepointCommand::Rollback(_)))))
        })
    }

    pub fn take_notices(&mut self) -> Vec<String> {
        if matches!(self.message_level, "warning" | "error") {
            self.notices.clear();
        }
        std::mem::take(&mut self.notices)
    }

    pub fn describe_prepared(&self, source: &[u8]) -> Result<PreparedMetadata, crate::QueryError> {
        self.prepare(source).map_err(crate::QueryError::report)
    }

    fn prepare(&self, source: &[u8]) -> Result<PreparedMetadata, QueryError> {
        let normalized = postgres_ddl::function_insert(source, &self.functions)?;
        let source = normalized.as_deref().unwrap_or(source);
        let parsed = parse(source, self.compile_settings())?;
        let count = usize::from(parsed.parameter_count().map_err(|error| match error {
            crate::PrepareError::Unsupported => QueryError::Unsupported,
            crate::PrepareError::TooManyParameters => QueryError::TooManyParameters,
        })?);
        let statement = parsed.classify::<QueryError>().map_err(QueryError::plan)?;
        let dependencies = RefCell::new(Vec::new());
        let (parameters, columns) = match statement {
            Statement::Session(SessionCommand::ReadVariables { projections, has_row }) if count == 0 => {
                let (columns, _) = self.read_variables(projections, has_row.ok_or(QueryError::Unsupported)?)?;
                (Vec::new(), columns)
            }
            Statement::Session(SessionCommand::ShowVariables { scope, like }) if count == 0 => {
                let (columns, _) = self.show_variables(scope, like)?;
                (Vec::new(), columns)
            }
            Statement::Transaction(_) | Statement::Ddl { .. } | Statement::Session(_) if count == 0 => {
                (Vec::new(), Vec::new())
            }
            Statement::Select { query, explain: None } => {
                if let Some(relation) = query.single_table().and_then(system_view::resolve) {
                    let plan = system_view::select_plan(query, relation, true)?;
                    (plan.parameter_types(count), plan.columns().to_vec())
                } else {
                    let access = self.prepare_access(self.database.as_bytes(), Some(&dependencies))?;
                    let plan = compile_read(&access, query, true)?;
                    (plan.parameter_types(count), plan.columns().to_vec())
                }
            }
            Statement::Write(write) => {
                let access = self.prepare_access(self.database.as_bytes(), Some(&dependencies))?;
                (compile_write(&access, write, true)?.parameter_types(count), Vec::new())
            }
            _ => return Err(QueryError::Unsupported),
        };
        Ok(PreparedMetadata {
            database: self.database.clone(),
            dependencies: dependencies.into_inner(),
            parameters,
            columns,
        })
    }

    fn prepare_access<'s>(
        &'s self,
        database: &'s [u8],
        dependencies: Option<&'s RefCell<Vec<RelationDependency>>>,
    ) -> Result<Access<'s>, QueryError> {
        let snapshot = self.instance.engine().snapshot(self.active.as_ref())
            .map_err(QueryError::Transaction)?;
        Ok(Access { instance: &self.instance, snapshot, database, dependencies })
    }

    fn read_access<'s>(&'s self, database: &'s [u8]) -> Result<Access<'s>, QueryError> {
        let snapshot = self.instance.engine().snapshot(self.active.as_ref())
            .map_err(QueryError::Transaction)?;
        Ok(Access { dependencies: None, instance: &self.instance, snapshot, database })
    }

    fn execute_ddl(&mut self, command: DdlStatement<'_>, source: &[u8], original: &[u8]) -> Result<Reply, QueryError> {
        let create = matches!(&command, DdlStatement::CreateTable(_));
        let tag = match &command {
            DdlStatement::CreateTable(_) => "CREATE TABLE",
            DdlStatement::RenameTable { .. } | DdlStatement::ChangeColumn { .. } | DdlStatement::AlterChecks { .. } | DdlStatement::AlterColumnType { .. } | DdlStatement::AlterColumnAttribute { .. } => "ALTER TABLE",
            DdlStatement::Domain { base, .. } => if base.is_some() { "CREATE DOMAIN" } else { "DROP DOMAIN" },
            DdlStatement::CreateComposite(_) => "CREATE TYPE",
            DdlStatement::DropComposite(_) => "DROP TYPE",
            DdlStatement::CreateView { .. } => "CREATE VIEW",
            DdlStatement::DropView { .. } => "DROP VIEW",
            DdlStatement::AttachDefault { .. } | DdlStatement::TablePersistence { .. } => "ALTER TABLE",
            DdlStatement::IndexStatistics { .. } => "ALTER INDEX",
            DdlStatement::CommentTable { .. } => "COMMENT",
            DdlStatement::DropTables { .. } => "DROP TABLE",
            DdlStatement::CreateIndex(_) => "CREATE INDEX",
            DdlStatement::DropIndex { .. } => "DROP INDEX",
            DdlStatement::CreateDatabase { .. } => "CREATE DATABASE",
            DdlStatement::DropDatabase { .. } => "DROP DATABASE",
        };
        let result = self.ddl(command, source, original);
        self.next.read_only = None;
        result?;
        if create {
            self.track_create_table(original)?;
        }
        Ok(Reply::Command(tag, None))
    }

    pub fn query(
        &mut self,
        query: &[u8],
        prepared: Option<(&PreparedMetadata, &[Value])>,
        failed_transaction: bool,
        mut emit: impl FnMut(
            &[crate::SelectColumn],
            Vec<Vec<Value>>,
        ) -> Result<(), crate::OutputError>,
    ) -> Result<Reply, crate::QueryError> {
        self.execute(query, prepared, failed_transaction, |columns, rows| {
            emit(columns, rows).map_err(QueryError::from)
        }).map_err(crate::QueryError::report)
    }

    fn execute(
        &mut self, query: &[u8], prepared: Option<(&PreparedMetadata, &[Value])>,
        failed_transaction: bool,
        mut emit: impl FnMut(&[crate::SelectColumn], Vec<Vec<Value>>) -> Result<(), QueryError>,
    ) -> Result<Reply, QueryError> {
        self.execute_query(query, prepared, failed_transaction, &mut emit)
    }

    fn execute_query(
        &mut self,
        query: &[u8],
        prepared: Option<(&PreparedMetadata, &[Value])>,
        failed_transaction: bool,
        emit: &mut dyn FnMut(
            &[crate::SelectColumn],
            Vec<Vec<Value>>,
        ) -> Result<(), QueryError>,
    ) -> Result<Reply, QueryError> {
        let folded = postgres_ddl::fold_identifiers(query);
        let query = folded.as_slice();
        let postgres_source = query;
        if self.current_role.is_some() {
            // Roles without grants may change session state but cannot access user data.
            let parsed = parse(query, self.compile_settings())?;
            match parsed.classify::<QueryError>().map_err(QueryError::plan)? {
                Statement::Transaction(_) | Statement::Session(SessionCommand::AssumeRole(_)
                    | SessionCommand::SetRole(_) | SessionCommand::ShowSetting(_)
                    | SessionCommand::ResetSetting(_) | SessionCommand::SetVariable(_)) => {}
                _ => return Err(QueryError::semantic("42501", "permission denied for current role")),
            }
        }
        let temporary = self.prepare_temporary_tables(query);
        let query = temporary.as_deref().unwrap_or(query);
        // Bind supported DDL before any dialect-specific transformation can discard attributes.
        let first = parser::first_token(query, parser::SqlMode::postgres()).unwrap_or_default();
        if prepared.is_none() && first.eq_ignore_ascii_case(b"do") {
            if let Ok(parsed) = parse(query, self.compile_settings()) {
                if let Ok(Statement::Block { steps, source }) = parsed.classify::<QueryError>() {
                    if failed_transaction { return Err(QueryError::FailedTransaction); }
                    return self.record_block(steps, source);
                }
            }
        }
        let mut resolved = None;
        if prepared.is_none() && [b"create".as_slice(), b"alter", b"drop"].iter().any(|word| first.eq_ignore_ascii_case(word)) {
            if let Ok(parsed) = parse(query, self.compile_settings()) {
                if let Some(function) = parsed.integer_function() {
                    if failed_transaction { return Err(QueryError::FailedTransaction); }
                    let tag = if function.body.is_some() { "CREATE FUNCTION" } else { "DROP FUNCTION" };
                    if self.integer_function(function, query)? {
                        self.next.read_only = None;
                        return Ok(Reply::Command(tag, None));
                    }
                }
                if let Some(child) = parsed.create_partition() {
                    if failed_transaction { return Err(QueryError::FailedTransaction); }
                    self.create_partition(child, query.trim_ascii(), postgres_source)?;
                    self.next.read_only = None;
                    return Ok(Reply::Command("CREATE TABLE", None));
                }
                let rebound;
                let parsed = if let Ok(Statement::Ddl {command:DdlStatement::CreateTable(table),source}) = parsed.classify::<QueryError>() {
                    resolved = self.resolve_domain_types(&table, source)?;
                    if let Some(definition) = &resolved {
                        rebound = parse(definition, self.compile_settings())?;
                        &rebound
                    } else { &parsed }
                } else { &parsed };
                if let Ok(Statement::Ddl { command, source }) = parsed.classify::<QueryError>() {
                    if let DdlStatement::CreateTable(table) = &command {
                        if table.is_partitioned() {
                            if failed_transaction { return Err(QueryError::FailedTransaction); }
                            self.validate_partition_key(table)?;
                        }
                    }
                    let native = match &command {
                        DdlStatement::CreateTable(_) => true,
                        DdlStatement::RenameTable { from, .. } if from.database.is_some() => true,
                        DdlStatement::ChangeColumn { .. } | DdlStatement::AlterColumnAttribute { .. }
                        | DdlStatement::AlterChecks { .. } | DdlStatement::CreateIndex(_)
                        | DdlStatement::Domain { .. } | DdlStatement::CreateComposite(_) | DdlStatement::DropComposite(_)
                        | DdlStatement::CreateView { .. } | DdlStatement::DropView { .. }
                        | DdlStatement::AttachDefault { .. } | DdlStatement::TablePersistence { .. } | DdlStatement::IndexStatistics { .. }
                        | DdlStatement::DropIndex { .. } => true,
                        _ => false,
                    };
                    if native {
                        if failed_transaction { return Err(QueryError::FailedTransaction); }
                        return self.execute_ddl(command, source, postgres_source);
                    }
                }
            }
        }
        let query = resolved.as_deref().unwrap_or(query);
        let insert_normalized = self.normalize_postgres_insert(query)?;
        let query = insert_normalized.as_deref().unwrap_or(query);
        let composite_normalized = self.normalize_postgres_composite(query)?;
        let query = composite_normalized.as_ref().map_or(query, |query| query.sql.as_slice());
        let mut composite_emit = |columns: &[crate::SelectColumn], rows: Vec<Vec<Value>>| {
            if let Some(normalized) = composite_normalized.as_ref() {
                normalized.emit(columns, rows, emit)
            } else {
                emit(columns, rows)
            }
        };
        let mut emit = &mut composite_emit;
        let settings = self.compile_settings();
        let current_database = self.database.clone();
        let (database, parameters, dependencies) = prepared.map_or(
            (current_database.as_str(), None, &[][..]),
            |(metadata, values)| (metadata.database.as_str(), Some(values), metadata.dependencies.as_slice()),
        );
        let database = database.as_bytes();
        let insert_source = postgres_ddl::function_insert(query, &self.functions)?;
        let query = insert_source.as_deref().unwrap_or(query);
        let function_insert_normalized = self.normalize_postgres_insert(query)?;
        let query = function_insert_normalized.as_deref().unwrap_or(query);
        self.execute_before_update_triggers(query)?;
        if let Some(utility) = postgres_ddl::utility(query).filter(|utility| {
            !matches!(utility, postgres_ddl::Utility::UpdateComposite(_))
                || !parse(query, settings).is_ok_and(|parsed| {
                    matches!(parsed.classify::<QueryError>(), Ok(Statement::Write(_)))
                })
        }) {
            if failed_transaction {
                return Err(QueryError::FailedTransaction);
            }
            let snapshot = self.instance.engine().snapshot(self.active.as_ref()).map_err(QueryError::Transaction)?;
            let database_name = std::str::from_utf8(database).map_err(|_| QueryError::Syntax)?;
            match utility {
                postgres_ddl::Utility::Noop(tag) => {
                    return Ok(Reply::Command(tag, None));
                }
                postgres_ddl::Utility::RenameConstraint { relation, name, replacement, only } => {
                    self.catalog.rename_check_constraint(&relation, &name, &replacement, only)?;
                    return Ok(Reply::Command("ALTER TABLE", None));
                }
                postgres_ddl::Utility::RenameIndex { name, replacement, if_exists } => {
                    if !postgres_catalog::index_exists(&self.instance, &snapshot, database_name, &name, &self.catalog)? {
                        if if_exists {
                            self.notices.push(format!("relation {name:?} does not exist, skipping"));
                            return Ok(Reply::Command("ALTER INDEX", None));
                        }
                        return Err(QueryError::semantic("42P01", format!("relation {name:?} does not exist")));
                    }
                    if self.current_role.is_some() {
                        return Err(QueryError::semantic("42501", format!("must be owner of index {name}")));
                    }
                    self.catalog.rename_index(&name, &replacement);
                    return Ok(Reply::Command("ALTER INDEX", None));
                }
                postgres_ddl::Utility::RenameView { name, replacement } => {
                    if !self.catalog.views.contains_key(&name) {
                        return Err(QueryError::semantic("42P01", format!("relation {name:?} does not exist")));
                    }
                    if self.current_role.is_some() {
                        return Err(QueryError::semantic("42501", format!("must be owner of view {name}")));
                    }
                    if let Some(view) = self.catalog.views.remove(&name) {
                        self.catalog.views.insert(replacement, view);
                    }
                    return Ok(Reply::Command("ALTER VIEW", None));
                }
                postgres_ddl::Utility::Comment { relation, column, value } => {
                    if !postgres_catalog::relation_exists(&self.instance, &snapshot, database_name, &relation, &self.catalog)? {
                        return Err(QueryError::semantic("42P01", format!("relation {relation:?} does not exist")));
                    }
                    self.catalog.column_comments.insert((relation, column), value);
                    return Ok(Reply::Command("COMMENT", None));
                }
                postgres_ddl::Utility::CreateIndex { relation, name, definition, columns } => {
                    self.catalog.index_tables.insert(name, (relation.clone(), columns));
                    self.catalog.indexes.entry(relation).or_default().push(definition);
                    return Ok(Reply::Command("CREATE INDEX", None));
                }
                postgres_ddl::Utility::AlterIndexStatistics { name, column, target } => {
                    if column <= 0 || column > 32767 {
                        return Err(QueryError::semantic("22023", "column number must be in range from 1 to 32767").positioned(36));
                    }
                    let Some((_relation, columns)) = self.catalog.index_tables.get(&name) else {
                        return Err(QueryError::semantic("42P01", format!("relation {name:?} does not exist")));
                    };
                    let slot = usize::try_from(column - 1).map_err(|_| QueryError::InvalidParameters)?;
                    let Some(definition) = columns.get(slot) else {
                        return Err(QueryError::semantic("42703", format!("column number {column} of relation {name:?} does not exist")));
                    };
                    if !(definition.starts_with('(') && definition.ends_with(')')) {
                        return Err(QueryError::semantic(
                            "0A000",
                            format!("cannot alter statistics on non-expression column {:?} of index {:?}", definition.trim_matches('"'), name),
                        ).hinted("Alter statistics on table column instead."));
                    }
                    if !(-1..=10_000).contains(&target) {
                        return Err(QueryError::semantic("22023", format!("statistics target {target} is not in the range -1 to 10000")));
                    }
                    if target < 0 {
                        self.catalog.index_statistics.remove(&(name, slot));
                    } else {
                        self.catalog.index_statistics.insert((name, slot), target);
                    }
                    return Ok(Reply::Command("ALTER INDEX", None));
                }
                postgres_ddl::Utility::CreateTrigger { relation, function } => {
                    self.catalog.triggers.insert(relation, function);
                    return Ok(Reply::Command("CREATE TRIGGER", None));
                }
                postgres_ddl::Utility::Table(name) => {
                    if !postgres_catalog::relation_exists(&self.instance, &snapshot, database_name, &name, &self.catalog)? {
                        return Err(QueryError::semantic("42P01", format!("relation {name:?} does not exist"))
                            .positioned(7));
                    }
                    return Err(QueryError::Unsupported);
                }
                postgres_ddl::Utility::Reindex(name) => {
                    if !postgres_catalog::relation_exists(&self.instance, &snapshot, database_name, &name, &self.catalog)? {
                        return Err(QueryError::semantic("42704", format!("relation {name:?} does not exist")));
                    }
                    return Ok(Reply::Command("REINDEX", None));
                }
                postgres_ddl::Utility::CreateFunction { name, function } => {
                    self.trigger_commands.remove(&name);
                    if let Ok(parsed) = parser::parse(query, parser::SqlMode::postgres(), parser::ParseMode::Sql,
                        parser::StackBounds { low: 0, high: usize::MAX }) {
                        if let Some(command) = parser::routine::trigger_execute(parsed.root()) {
                            let span = parsed.root().span();
                            let line = 1 + query[span.start..span.end].iter().filter(|&&c| c == b'\n').count();
                            self.trigger_commands.insert(name.clone(), (command.to_vec(), line));
                        }
                    }
                    self.functions.insert(name, function);
                    return Ok(Reply::Command("CREATE FUNCTION", None));
                }
                postgres_ddl::Utility::DropFunction { name, arguments } => {
                    let Some(function) = self.functions.get(&name) else {
                        return Err(QueryError::semantic("42883", format!("function {name}({arguments}) does not exist")));
                    };
                    if function.arguments != arguments {
                        return Err(QueryError::semantic("42883", format!("function {name}({arguments}) does not exist")));
                    }
                    let dependent = self.instance.list_tables(&snapshot, database_name)
                        .map_err(QueryError::catalog)?
                        .into_iter()
                        .find(|table| table.table.postgres_definition.as_ref().is_some_and(|source| {
                            String::from_utf8_lossy(source).to_ascii_lowercase().contains(&format!("{name}("))
                        }));
                    if let Some(table) = dependent {
                        let display_arguments = if arguments == "int" || arguments == "int4" {
                            "integer".to_owned()
                        } else if arguments.is_empty() {
                            String::new()
                        } else {
                            arguments.clone()
                        };
                        return Err(QueryError::semantic(
                            "2BP01",
                            format!("cannot drop function {name}({display_arguments}) because other objects depend on it"),
                        ).detailed(format!("table {} depends on function {name}({display_arguments})", table.name))
                        .hinted("Use DROP ... CASCADE to drop the dependent objects too."));
                    }
                    self.trigger_commands.remove(&name);
                    self.functions.remove(&name);
                    return Ok(Reply::Command("DROP FUNCTION", None));
                }
                postgres_ddl::Utility::RenameColumn { relation, column, replacement, if_exists } => {
                    return self.rename_postgres_column(database_name, &relation, &column, &replacement, if_exists);
                }
                postgres_ddl::Utility::AlterColumnType { relation, column, data_type, if_exists } => {
                    return self.alter_postgres_column_type(database_name, &relation, &column, &data_type, if_exists);
                }
                postgres_ddl::Utility::AlterAttributeOptions { relation, column, options, reset } => {
                    if let Some(namespace) = options.iter().find_map(|option| {
                        let name = option.split('=').next().unwrap_or_default();
                        name.contains('.').then(|| name.split('.').next().unwrap_or_default())
                    }) {
                        return Err(QueryError::semantic("42704", format!("unrecognized parameter namespace {namespace:?}")));
                    }
                    let attributes = self.catalog.attribute_options.entry((relation, column)).or_default();
                    for option in options {
                        let name = option.split(['=', ' ']).next().unwrap_or_default().trim();
                        if name == "pg_attver" {
                            continue;
                        }
                        if reset {
                            attributes.retain(|current| current.split('=').next() != Some(name));
                        } else {
                            let name = name.to_owned();
                            attributes.retain(|current| current.split('=').next() != Some(name.as_str()));
                            attributes.insert(option.replace(' ', ""));
                        }
                    }
                    return Ok(Reply::Command("ALTER TABLE", None));
                }
                postgres_ddl::Utility::DetachPartition { parent, child } => {
                    self.catalog.attached_parent.remove(&child);
                    if self.catalog.default_partitions.get(&parent) == Some(&child) {
                        self.catalog.default_partitions.remove(&parent);
                    }
                    return Ok(Reply::Command("ALTER TABLE", None));
                }
                postgres_ddl::Utility::CreateView { name, query } => {
                    self.catalog.views.insert(name.clone(), query);
                    self.rewrite_composite_references(database_name, &name, None)?;
                    return Ok(Reply::Command("CREATE VIEW", None));
                }
                postgres_ddl::Utility::DropView { name } => {
                    self.catalog.views.remove(&name);
                    return Ok(Reply::Command("DROP VIEW", None));
                }
                postgres_ddl::Utility::CreateType { name, definition } => {
                    if let Some(definition) = definition {
                        self.catalog.types.insert(name, definition);
                    }
                    return Ok(Reply::Command("CREATE TYPE", None));
                }
                postgres_ddl::Utility::DropType { name } => {
                    self.catalog.types.remove(&name);
                    return Ok(Reply::Command("DROP TYPE", None));
                }
                postgres_ddl::Utility::Do(body) => {
                    self.execute_postgres_do(&body, failed_transaction)?;
                    return Ok(Reply::Command("DO", None));
                }
                postgres_ddl::Utility::UpdateComposite(source) => {
                    return self.update_postgres_composite(database_name, &source);
                }
                postgres_ddl::Utility::AlterType { name, actions, cascade } => {
                    return self.alter_postgres_type(database_name, &name, &actions, cascade);
                }
                postgres_ddl::Utility::CreateTypedTable { name, data_type } => {
                    let definition = self.catalog.types.get(&data_type).cloned().ok_or_else(|| {
                        QueryError::semantic("42P01", format!("type {data_type:?} does not exist"))
                    })?;
                    let elements = postgres_ddl::table_elements(&definition).ok_or(QueryError::Syntax)?;
                    let sql = format!("create table {name} ({})", elements.join(", "));
                    self.execute_query(sql.as_bytes(), None, failed_transaction, &mut |_, _| Ok(()))?;
                    self.catalog.typed_tables.insert(data_type, name);
                    return Ok(Reply::Command("CREATE TABLE", None));
                }
                postgres_ddl::Utility::RenameTable { relation, replacement, if_exists } => {
                    return self.rename_postgres_table(database_name, &relation, &replacement, if_exists);
                }
                postgres_ddl::Utility::AlterActions { relation, actions, if_exists } => {
                    for action in actions {
                        let prefix = if if_exists { "if exists " } else { "" };
                        let sql = format!("alter table {prefix}{relation} {action}");
                        self.execute_query(sql.as_bytes(), None, failed_transaction, &mut *emit)?;
                    }
                    return Ok(Reply::Command("ALTER TABLE", None));
                }
            }
        }
        if parameters.is_none() {
            let snapshot = self.instance.engine().snapshot(self.active.as_ref()).map_err(QueryError::Transaction)?;
            let database_name = std::str::from_utf8(database).map_err(|_| QueryError::Syntax)?;
            if let Some(rows) = postgres_catalog::select(&self.instance, &snapshot, database_name, query, &self.catalog) {
                if failed_transaction {
                    return Err(QueryError::FailedTransaction);
                }
                return self.emit_settings(rows?, &mut emit);
            }
        }
        let point = (!failed_transaction && parameters.is_none()).then(|| PointRead::recognize(query)).flatten();
        if let Some(point) = point.filter(|point| self.point_reads.contains(database, *point, settings)) {
            return self.execute_read(database, &mut emit, |access, cache| {
                cache.compile(access, point, None, settings)
            });
        }
        let parsed = parse(query, settings)?;
        if let Some(values) = parameters {
            let count = parsed.parameter_count().map_err(|_| QueryError::InvalidParameters)?;
            if usize::from(count) != values.len() {
                return Err(QueryError::InvalidParameters);
            }
        }
        let statement = parsed.classify::<QueryError>().map_err(QueryError::plan)?;
        if failed_transaction && !matches!(statement,
            Statement::Transaction(TransactionCommand::Commit | TransactionCommand::Rollback)
            | Statement::Session(SessionCommand::Savepoint(SavepointCommand::Rollback(_))))
        {
            return Err(QueryError::FailedTransaction);
        }
        let original_query = query;
        match statement {
            Statement::Transaction(command) => {
                let (command, tag) = match command {
                    TransactionCommand::Begin => (command, "BEGIN"),
                    TransactionCommand::Commit if !failed_transaction => (command, "COMMIT"),
                    _ => (TransactionCommand::Rollback, "ROLLBACK"),
                };
                self.transaction(command)?;
                self.explicit_block = matches!(command, TransactionCommand::Begin);
                Ok(Reply::Command(tag, None))
            },
            Statement::Session(SessionCommand::Prepare { name, sql }) => {
                let name = std::str::from_utf8(name).map_err(|_| QueryError::Syntax)?;
                let sql = std::str::from_utf8(sql).map_err(|_| QueryError::Syntax)?;
                if self.prepared_sql.contains_key(name) {
                    return Err(QueryError::semantic("42P05", format!("prepared statement {name:?} already exists")));
                }
                self.prepared_sql.insert(name.to_owned(), sql.to_owned());
                Ok(Reply::Command("PREPARE", None))
            }
            Statement::Session(SessionCommand::Deallocate(name)) => {
                let name = std::str::from_utf8(name).map_err(|_| QueryError::Syntax)?;
                if self.prepared_sql.remove(name).is_none() {
                    return Err(QueryError::semantic("26000", format!("prepared statement {name:?} does not exist")));
                }
                Ok(Reply::Command("DEALLOCATE", None))
            }
            Statement::Session(SessionCommand::UseDatabase(database)) => {
                self.select_database(database).map(|()| Reply::Command("USE", None))
            }
            Statement::Session(SessionCommand::SetNames { charset, collation })
                if charset.eq_ignore_ascii_case(b"utf8mb4")
                    && collation
                        .is_none_or(|name| name.eq_ignore_ascii_case(b"utf8mb4_bin")) =>
            {
                Ok(Reply::Command("SET", None))
            }
            Statement::Session(SessionCommand::CreateRole { name, login, conditional }) =>
                self.change_role(name, Some(login), conditional),
            Statement::Session(SessionCommand::DropRole { name, conditional }) =>
                self.change_role(name, None, conditional),
            Statement::Session(SessionCommand::AssumeRole(name)) => self.assume_role(Some(name)),
            Statement::Session(SessionCommand::SetRole(crate::statement::RoleActivation::None)) => self.assume_role(None),
            Statement::Session(SessionCommand::ResetSetting(name)) => {
                if name.eq_ignore_ascii_case(b"role") {
                    self.assume_role(None)?;
                } else {
                    self.set_session(VariableAssignment { name, value: VariableValue::Default })?;
                }
                Ok(Reply::Command("RESET", None))
            }
            Statement::Session(SessionCommand::ShowSetting(name)) => {
                let text = if name.eq_ignore_ascii_case(b"client_min_messages") {
                    self.message_level
                } else if name.eq_ignore_ascii_case(b"role") {
                    self.current_role.as_deref().unwrap_or("none")
                } else {
                    return Err(QueryError::UnknownVariable);
                };
                let value = settings_view::text(text);
                emit(&[settings_view::column(name, &value)], vec![vec![value]])?;
                Ok(Reply::Rows)
            }
            Statement::Session(SessionCommand::SetVariable(Some(variable))) => {
                self.set_session(variable).map(|()| Reply::Command("SET", None))
            }
            Statement::Session(SessionCommand::SetGlobalVariables(variables)) => {
                let changes = variables.into_iter().map(|variable| {
                    let key = Key::named(variable.name).ok_or(QueryError::UnknownVariable)?;
                    Ok((key, setting_input(variable.value)?))
                }).collect::<Result<Vec<_>, QueryError>>()?;
                self.update_global(&changes).map(|()| Reply::Command("SET", None))
            }
            Statement::Session(SessionCommand::ReadVariables { projections, has_row }) => {
                let rows = self.read_variables(projections, has_row.ok_or(QueryError::Unsupported)?)?;
                self.emit_settings(rows, &mut emit)
            }
            Statement::Session(SessionCommand::ShowVariables { scope, like }) => {
                let rows = self.show_variables(scope, like)?;
                self.emit_settings(rows, &mut emit)
            }
            Statement::Session(SessionCommand::SetTransaction(settings)) => {
                self.set_transaction(settings).map(|()| Reply::Command("SET", None))
            }
            Statement::Session(SessionCommand::Savepoint(point)) => {
                let tag = match point {
                    SavepointCommand::Create(_) => "SAVEPOINT",
                    SavepointCommand::Rollback(_) => "ROLLBACK TO",
                    SavepointCommand::Release(_) => "RELEASE",
                };
                self.savepoint(point).map(|()| Reply::Command(tag, None))
            }
            Statement::Block { steps, source } => self.record_block(steps, source),
            Statement::Ddl { command, source } => self.execute_ddl(command, source, postgres_source),
            Statement::Select {
                query,
                explain: None,
            } => self.read(database, query, parameters, dependencies, point, &mut emit)
                .map_err(|error| relation_error(error, original_query)),
            Statement::Write(write) => {
                if let Some(target) = write.single_table().filter(|_| write.is_insert()) {
                    let relation = std::str::from_utf8(target.name).map_err(|_| QueryError::Syntax)?;
                    if let Some(function) = self.catalog.triggers.get(relation) {
                        let (sql, line) = self.trigger_commands.get(function).ok_or(QueryError::Unsupported)?;
                        let parsed = parse(sql, self.compile_settings())?;
                        let partition = parsed.create_partition().ok_or(QueryError::Unsupported)?;
                        let parent = TableReference {
                            database: partition.parent.database.map(parser::Node::as_text),
                            name: partition.parent.table.as_text(),
                        };
                        let active = table_name(database, target)?;
                        let affected = table_name(database, parent)?;
                        if active.table == affected.table && active.database == affected.database {
                            return Err(QueryError::semantic(
                                "0A000",
                                format!("cannot CREATE TABLE .. PARTITION OF {relation:?} because it is being used by active queries in this session"),
                            ).contextual(format!(
                                "SQL statement \"{}\"\nPL/pgSQL function {function}() line {line} at EXECUTE",
                                String::from_utf8_lossy(sql)
                            )));
                        }
                        return Err(QueryError::Unsupported);
                    }
                }
                self.write(database, write, parameters, dependencies)
            }
            _ => Err(QueryError::Unsupported),
        }
    }

    fn read(
        &mut self,
        database: &[u8],
        query: crate::QuerySource<'_>,
        parameters: Option<&[Value]>,
        dependencies: &[RelationDependency],
        point: Option<PointRead<'_>>,
        emit: &mut impl FnMut(
            &[crate::SelectColumn],
            Vec<Vec<Value>>,
        ) -> Result<(), QueryError>,
    ) -> Result<Reply, QueryError> {
        if let Some(relation) = query.single_table().and_then(system_view::resolve) {
            let config = self.config.snapshot();
            let select = |access: &Access<'_>| {
                system_view::select(access, query, relation, &config, parameters)
            };
            let rows = if relation == system_view::Relation::InstanceSettings {
                select(&self.read_access(database)?)?
            } else {
                self.with_read_access(database, |access, _| select(access))?
            };
            return self.emit_settings(rows, emit);
        }
        if let Some(target) = query.single_table().filter(|_| parameters.is_none()) {
            if query.projects_tableoid() {
                let rows = self.read_access(database)?.select_tableoid(target, query)?;
                return self.emit_settings(rows, emit);
            }
            if let Some(rows) = self.read_view(database, target, query)? {
                return self.emit_settings(rows, emit);
            }
        }
        let settings = self.compile_settings();
        self.execute_read(database, emit, |access, cache| {
            if let Some(point) = point {
                return cache.compile(access, point, Some(query), settings);
            }
            access.check_dependencies(dependencies)?;
            let plan = compile_read(access, query, parameters.is_some())?;
            let parameters = parameters.unwrap_or_default().to_vec();
            Ok(ReadExecution::Ordinary(plan, parameters))
        })
    }

    fn execute_read(
        &mut self,
        database: &[u8],
        emit: &mut impl FnMut(
            &[crate::SelectColumn],
            Vec<Vec<Value>>,
        ) -> Result<(), QueryError>,
        compile: impl FnOnce(&Access<'_>, &mut PointReads) -> Result<ReadExecution, QueryError>,
    ) -> Result<Reply, QueryError> {
        let columns = self.with_read_access(database, |access, cache| {
            let execution = compile(access, cache)?;
            let (plan, parameters) = execution.parts();
            // A single row can contain a large LOB. Let socket backpressure
            // suspend the scan before the executor materializes the next row.
            let columns = plan.columns();
            plan.execute(parameters, access, Default::default(), Default::default(), |mut batches| {
                while let Some(batch) = batches.next_batch(NonZeroUsize::MIN)? {
                    emit(columns, batch)?;
                }
                Ok(())
            })?;
            Ok(columns.to_vec())
        })?;
        emit(&columns, Vec::new())?;
        Ok(Reply::Rows)
    }

    fn with_read_access<T>(
        &mut self,
        database: &[u8],
        operation: impl FnOnce(&Access<'_>, &mut PointReads) -> Result<T, QueryError>,
    ) -> Result<T, QueryError> {
        let temporary = self.active.is_none()
            && self.autocommit()
            && (self.next.isolation.is_some() || self.next.read_only.is_some());
        if self.active.is_none() && (!self.autocommit() || temporary) {
            self.begin()?;
        }
        let result = (|| {
            let access = Access {
                instance: &self.instance,
                snapshot: self.instance.engine().snapshot(self.active.as_ref())
                    .map_err(QueryError::Transaction)?,
                database,
                dependencies: None,
            };
            operation(&access, &mut self.point_reads)
        })();
        if temporary {
            let command = if result.is_ok() {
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

    fn publish_table(&mut self, table: crate::ddl::CreateTable<'_>, source: &[u8], postgres_source: &[u8]) -> Result<(), QueryError> {
        let columns = table
            .bind_elements_for_storage::<()>(true)
            .map_err(|_| QueryError::Unsupported)?;
        if !columns.indexes.is_empty() {
            return Err(QueryError::Unsupported);
        }
        let partitions = columns.partition.map_or(1, |hash| hash.count);
        if columns.partition.is_some() {
            let limit = Key::named(b"max_partition_num").ok_or(QueryError::UnknownVariable)?;
            if matches!(self.config.snapshot().effective.get(limit), Setting::Signed(max) if partitions as i64 > *max) {
                return Err(QueryError::Unsupported);
            }
        }
        let schema = if columns.partition.is_none() && table.row_types().next().is_none()
            && crate::Table::validate_layout(&columns.columns).is_ok()
        {
            let schema = catalog_metadata::native_table::VersionedColumns::initial(columns.columns.clone());
            crate::Table::validate_columns(&schema).is_ok().then_some(schema)
        } else { None };
        Table::layout_for(columns.columns)?.checks(&table)?;
        if table.row_types().next().is_some() {
            let snapshot = self.instance.engine().snapshot(self.active.as_ref()).map_err(QueryError::Transaction)?;
            Access { dependencies: None, instance: &self.instance, snapshot, database: self.database.as_bytes() }.records(&table)?;
        }
        self.check_ddl_access()?;
        let name = table_name(self.database.as_bytes(), table.target)?;
        let result = if let Some(tx) = self.active.as_ref() {
            self.instance.create_postgres_table_in(tx, name, source, postgres_source, partitions, schema.as_ref())
        } else {
            self.instance.create_postgres_table(name, source, postgres_source, partitions, schema.as_ref())
        };
        match result {
            Ok(_) => {
                let name = String::from_utf8_lossy(table.target.name);
                if !name.starts_with("__pg_temp_") && !self.catalog.relation_order.iter().any(|relation| relation == &name) {
                    self.catalog.relation_order.push(name.into_owned());
                }
                Ok(())
            }
            Err(native_catalog::Error::TableExists) if table.if_not_exists => {
                self.notices.push(format!(
                    "relation {:?} already exists, skipping",
                    String::from_utf8_lossy(table.target.name),
                ));
                Ok(())
            }
            Err(native_catalog::Error::TableExists) => Err(QueryError::semantic(
                "42P07",
                format!("relation {:?} already exists", String::from_utf8_lossy(table.target.name)),
            )),
            Err(error) => Err(QueryError::catalog(error)),
        }
    }

    fn ddl(&mut self, command: DdlStatement<'_>, source: &[u8], postgres_source: &[u8]) -> Result<(), QueryError> {
        match command {
            DdlStatement::RenameTable { from, to } => {
                self.begin_ddl()?;
                let from = table_name(self.database.as_bytes(), from)?;
                let to = table_name(self.database.as_bytes(), to)?;
                ddl::Ddl::new(self.instance.engine()).rename_table(from, to)
            }
            DdlStatement::Domain { name, base, cascade } => self.change_domain(name, base.map(|span| &source[span.start..span.end]), cascade),
            DdlStatement::CreateComposite(def) => self.create_composite(def, source),
            DdlStatement::DropComposite(target) => self.drop_composite(target),
            DdlStatement::CreateView { table, projections, replace } => self.create_view(table, &projections, source, replace),
            DdlStatement::DropView { table, if_exists } => self.drop_view(table, if_exists),
            DdlStatement::AttachDefault { parent, child } => self.attach_default(parent, child),
            DdlStatement::TablePersistence { table, unlogged } => self.set_persistence(table, unlogged),
            DdlStatement::IndexStatistics { name, column, position, target } => {
                self.check_ddl_access()?;
                let name = std::str::from_utf8(name).map_err(|_| QueryError::Syntax)?;
                if !(1..=32767).contains(&column) {
                    return Err(QueryError::semantic("22023", "column number must be in range from 1 to 32767")
                        .positioned(position));
                }
                let snapshot = self.instance.engine().snapshot(self.active.as_ref()).map_err(QueryError::Transaction)?;
                let (owner, index) = crate::rows::find_index(&self.instance, &snapshot, &self.database, name)?
                    .ok_or_else(|| QueryError::semantic("42P01", format!("relation {name:?} does not exist")))?;
                let attributes = crate::rows::index_attributes(&owner.table, &index)?;
                let attribute = attributes.get(column as usize - 1).ok_or_else(|| QueryError::semantic(
                    "42703", format!("column number {column} of relation {name:?} does not exist")))?;
                if attribute.expression.is_none() {
                    return Err(QueryError::semantic("0A000", format!(
                        "cannot alter statistics on non-expression column {:?} of index {name:?}", attribute.name))
                        .hinted("Alter statistics on table column instead."));
                }
                if !(-1..=10000).contains(&target) {
                    return Err(QueryError::semantic("22023", "statistics target must be between -1 and 10000"));
                }
                let table = native_catalog::TableName { database: &self.database, table: &owner.name };
                self.instance.set_index_statistics(self.active.as_ref(), table, index.tablet,
                    column as u16, u16::try_from(target).ok()).map_err(QueryError::catalog)
            }
            DdlStatement::CommentTable { table, comment } => {
                self.check_ddl_access()?;
                let name = table_name(self.database.as_bytes(), table)?;
                let text = comment.map(std::str::from_utf8).transpose().map_err(|_| QueryError::Syntax)?;
                self.instance.comment_table(self.active.as_ref(), name, text).map_err(|error| match error {
                    native_catalog::Error::TableNotFound => QueryError::semantic(
                        "42P01", format!("relation {:?} does not exist", name.table)),
                    error => QueryError::catalog(error),
                })
            }
            DdlStatement::CreateDatabase {
                name,
                if_not_exists,
            } => {
                let database = std::str::from_utf8(name).map_err(|_| QueryError::Syntax)?;
                self.begin_ddl()?;
                match ddl::Ddl::new(self.instance.engine()).create_database(database) {
                    Err(QueryError::Catalog(error))
                        if if_not_exists && matches!(&*error, native_catalog::Error::DatabaseExists) => Ok(()),
                    result => result,
                }
            }
            DdlStatement::DropDatabase { name, if_exists } => {
                let database = std::str::from_utf8(name).map_err(|_| QueryError::Syntax)?;
                if database == native_catalog::DEFAULT_DATABASE {
                    return Err(QueryError::Unsupported);
                }
                self.begin_ddl()?;
                match ddl::Ddl::new(self.instance.engine()).drop_database(database) {
                    Err(QueryError::Catalog(error))
                        if if_exists && matches!(&*error, native_catalog::Error::DatabaseNotFound) => Ok(()),
                    result => result,
                }
            }
            DdlStatement::CreateTable(table) => {
                validate_table_declaration(&table)?;
                if table.is_partitioned() {
                    partition::validate_parent(&table)?;
                }
                if table.query.is_some() || table.execute.is_some() {
                    return self.create_ctas(&table, source);
                }
                let schema = table.target.database;
                let temporary_schema = schema.is_some_and(|name| name.eq_ignore_ascii_case(b"pg_temp"));
                let persistent_schema = schema.is_some_and(|name| name.eq_ignore_ascii_case(b"public"));
                if table.unlogged && temporary_schema {
                    let position = source.windows(7).position(|text| text.eq_ignore_ascii_case(b"pg_temp"))
                        .map_or(1, |offset| offset + 1);
                    return Err(QueryError::semantic(
                        "0A000",
                        "only temporary relations may be created in temporary schemas",
                    ).positioned(position));
                }
                if table.temporary && persistent_schema {
                    let position = source.windows(6).position(|text| text.eq_ignore_ascii_case(b"public"))
                        .map_or(1, |offset| offset + 1);
                    return Err(QueryError::semantic(
                        "0A000",
                        "cannot create temporary relation in non-temporary schema",
                    ).positioned(position));
                }
                if table.unlogged && table.is_partitioned() {
                    return Err(QueryError::semantic("0A000", "partitioned tables cannot be unlogged"));
                }
                if let Some((span, parents)) = table.inheritance {
                    let definition = self.inherit_definition(source, span, parents)?;
                    let parsed = parse(&definition, self.compile_settings())?;
                    let Statement::Ddl { command: DdlStatement::CreateTable(inherited), .. } =
                        parsed.classify::<QueryError>().map_err(QueryError::plan)?
                    else { return Err(QueryError::InvalidRow) };
                    return self.publish_table(inherited, &definition, postgres_source);
                }
                self.publish_table(table, source, postgres_source)
            }
            DdlStatement::ChangeColumn { table, column, addition, if_exists, conditional } => {
                self.change_column(table, column, addition, if_exists, conditional, source)
            }
            DdlStatement::AlterChecks { table, actions, if_exists } => {
                self.alter_checks(table, actions, if_exists, source)
            }
            DdlStatement::AlterColumnAttribute { table, column, attribute, if_exists } => {
                self.alter_column_attribute(table, column, attribute, if_exists, source)
            }
            DdlStatement::AlterColumnType { table: target, column, data_type } => {
                let database = self.database.clone();
                let name = table_name(database.as_bytes(), target)?;
                let snapshot = self.instance.engine().snapshot(self.active.as_ref())
                    .map_err(QueryError::Transaction)?;
                let catalog = self.instance.find_table(&snapshot, name)
                    .map_err(QueryError::catalog)?.ok_or(QueryError::UnknownTable)?;
                let old_source = &catalog.definition;
                let parsed = parser::parse(
                    old_source,
                    parser::SqlMode::postgres(),
                    parser::ParseMode::Sql,
                    parser::StackBounds { low: 0, high: usize::MAX },
                ).map_err(|_| QueryError::InvalidRow)?;
                let create = parsed.root().create_table().ok_or(QueryError::InvalidRow)?;
                let old_type = create.elements.iter().find_map(|element| {
                    let definition = element.as_column_definition()?;
                    let [name] = parser::name_parts(definition.name) else { return None; };
                    catalog_metadata::name_matches(false, name.as_text(), column)
                        .then_some(definition.data_type)
                }).ok_or(QueryError::Unsupported)?;
                let replacement = source.get(data_type.span().start..data_type.span().end)
                    .ok_or(QueryError::Syntax)?;
                let mut revised = old_source.to_vec();
                revised.splice(old_type.span().start..old_type.span().end, replacement.iter().copied());
                let bind_columns = |source: &[u8]| {
                    let parsed = parse(source, self.compile_settings())?;
                    let Statement::Ddl { command: DdlStatement::CreateTable(table), .. } =
                        parsed.classify::<QueryError>().map_err(QueryError::plan)?
                    else {
                        return Err(QueryError::Unsupported);
                    };
                    table.bind_elements_for_storage::<()>(true)
                        .map_err(|_| QueryError::Unsupported).map(|elements| elements.columns)
                };
                let old_columns = bind_columns(old_source)?;
                let new_columns = bind_columns(&revised)?;
                let mut expected = old_columns.clone();
                let Some(slot) = old_columns.iter().position(|item|
                    catalog_metadata::name_matches(false, &item.name, column))
                else {
                    return Err(QueryError::Unsupported);
                };
                if !matches!(old_columns[slot].data_type, catalog_metadata::column_history::ColumnKind::Signed(_)) {
                    return Err(QueryError::Unsupported);
                }
                expected[slot].data_type = new_columns.get(slot).ok_or(QueryError::Unsupported)?.data_type;
                expected[slot].size = new_columns.get(slot).ok_or(QueryError::Unsupported)?.size;
                if !matches!(expected[slot].data_type, catalog_metadata::column_history::ColumnKind::Signed(_))
                    || expected != new_columns
                {
                    return Err(QueryError::Unsupported);
                }
                Table::layout_for(new_columns)?;
                self.check_ddl_access()?;
                if let Some(tx) = self.active.as_ref() {
                    self.instance.revise_table_in(tx, name, catalog.revision, &revised)
                } else {
                    self.instance.revise_table(name, catalog.revision, &revised)
                }.map_err(QueryError::catalog)
            }
            DdlStatement::CreateIndex(index) => {
                self.begin_ddl()?;
                let snapshot = self
                    .instance
                    .engine()
                    .snapshot(None)
                    .map_err(QueryError::Transaction)?;
                let access = Access { dependencies: None,
                    instance: &self.instance,
                    snapshot,
                    database: self.database.as_bytes(),
                };
                let reference = crate::TableReference {
                    database: index.database,
                    name: index.table,
                };
                let table = access.table(reference)?;
                let name = table_name(access.database, reference)?;
                let plan = crate::rows::IndexPlan::bind(&index, &table)?;
                match self.instance.create_index_with_definition(
                    name,
                    table.revision(),
                    index.name,
                    plan.lookup,
                    index.unique,
                    if plan.lookup == 0 { source } else { &[] },
                    |primary, row| table.backfill_key(&plan, index.unique, primary, row),
                ) {
                    Ok(()) => Ok(()),
                    Err(native_catalog::Error::IndexExists) if index.if_not_exists => Ok(()),
                    Err(error) => Err(QueryError::catalog(error)),
                }
            }
            DdlStatement::DropIndex { table, name } => {
                self.begin_ddl()?;
                let table = table_name(self.database.as_bytes(), table)?;
                self.instance
                    .drop_index(table, name)
                    .map_err(QueryError::catalog)
            }
            DdlStatement::DropTables {
                relations,
                if_exists,
            } => {
                self.check_ddl_access()?;
                let snapshot = self.instance.engine().snapshot(self.active.as_ref()).map_err(QueryError::Transaction)?;
                let database = self.database.clone();
                let available = self.instance.list_tables(&snapshot, &database).map_err(QueryError::catalog)?;
                let mut expanded = Vec::new();
                for table in relations {
                    let name = table_name(self.database.as_bytes(), table)?;
                    collect_partition_children(&available, name.table, &mut expanded);
                    expanded.push(name.table.to_owned());
                }
                expanded.dedup();
                for relation in &expanded {
                    if let Some(owner) = view::dependent_type(&self.instance, &snapshot, native_catalog::TableName{database:&database,table:relation})? {
                        return Err(QueryError::semantic("2BP01", format!("cannot drop table {relation} because type {owner} depends on it")));
                    }
                    if let Some(view) = view::dependent(&self.instance, &snapshot, &database, relation)? {
                        return Err(QueryError::semantic("2BP01", format!("cannot drop table {relation} because other objects depend on it"))
                            .detailed(format!("view {view} depends on type {relation}")));
                    }
                }
                for owner in available.iter().filter(|owner| !expanded.contains(&owner.name)) {
                    for target in &expanded {
                        if let Some((_, column)) = crate::rows::record::dependencies(&owner.table, target)?.first() {
                            return Err(QueryError::semantic("2BP01", format!(
                                "cannot drop table {target} because other objects depend on it"))
                                .detailed(format!("column {column} of table {} depends on type {target}", owner.name)));
                        }
                    }
                }
                for table in expanded {
                    let name = native_catalog::TableName { database: &database, table: &table };
                    let result = if let Some(tx) = self.active.as_ref() {
                        self.instance.drop_table_in(tx, name)
                    } else {
                        self.instance.drop_table(name)
                    };
                    match result {
                        Ok(_) => Ok(()),
                        Err(native_catalog::Error::TableNotFound) if if_exists => Ok(()),
                        Err(native_catalog::Error::TableNotFound) => Err(QueryError::semantic(
                            "42P01",
                            format!("table {table:?} does not exist"),
                        )),
                        Err(error) => Err(QueryError::catalog(error)),
                    }?;
                    self.catalog.relation_order.retain(|relation| relation != &table);
                }
                Ok(())
            }
        }
    }

    fn begin_ddl(&mut self) -> Result<(), QueryError> {
        self.transaction(TransactionCommand::Commit)?;
        self.check_ddl_access()
    }

    fn add_postgres_column(
        &mut self,
        database: &str,
        relation: &str,
        definition: &str,
        if_exists: bool,
    ) -> Result<Reply, QueryError> {
        let snapshot = self.instance.engine().snapshot(self.active.as_ref()).map_err(QueryError::Transaction)?;
        let name = native_catalog::TableName { database, table: relation };
        let Some(catalog) = self.instance.find_table(&snapshot, name).map_err(QueryError::catalog)? else {
            if if_exists {
                self.notices.push(format!("relation {relation:?} does not exist, skipping"));
                return Ok(Reply::Command("ALTER TABLE", None));
            }
            return Err(QueryError::semantic("42P01", format!("relation {relation:?} does not exist")));
        };
        let column = definition.split_whitespace().next().ok_or(QueryError::Syntax)?.trim_matches('"');
        if matches!(column, "xmin" | "xmax" | "cmin" | "cmax" | "ctid" | "tableoid") {
            return Err(QueryError::semantic(
                "42701",
                format!("column name {column:?} conflicts with a system column name"),
            ));
        }
        if definition.to_ascii_lowercase().contains("default") || definition.to_ascii_lowercase().contains("generated") {
            let tables = self.instance.list_tables(&snapshot, database).map_err(QueryError::catalog)?;
            if let Some(dependent) = tables.into_iter().find(|table| table.name != relation
                && table.table.postgres_definition.as_ref().is_some_and(|source| {
                    String::from_utf8_lossy(source).to_ascii_lowercase().contains(&format!(" {relation}"))
                }))
            {
                let column = postgres_ddl::table_elements(dependent.table.postgres_definition.as_deref().unwrap_or(&dependent.table.definition))
                    .unwrap_or_default().into_iter().find(|element| element.to_ascii_lowercase().contains(&format!(" {relation}")))
                    .and_then(|element| element.split_whitespace().next().map(str::to_owned)).unwrap_or_default();
                return Err(QueryError::semantic(
                    "0A000",
                    format!("cannot alter table {relation:?} because column \"{}.{column}\" uses its row type", dependent.name),
                ));
            }
            if let Some((view, _)) = self.catalog.views.iter().find(|(_, query)| query.to_ascii_lowercase().contains(&format!("::{relation}"))) {
                return Err(QueryError::semantic(
                    "0A000",
                    format!("cannot alter table {relation:?} because rule _RETURN on view {view} uses its row type"),
                ));
            }
        }
        let revised = postgres_ddl::add_column(&catalog.definition, definition, true).ok_or(QueryError::Syntax)?;
        let postgres_source = catalog.postgres_definition.as_deref().unwrap_or(&catalog.definition);
        let revised_postgres = postgres_ddl::add_column(postgres_source, definition, false).ok_or(QueryError::Syntax)?;
        self.revise_postgres_columns(database, relation, if_exists, revised, revised_postgres, Some(column), |mut values, layout| {
            values.push(layout.default(values.len()).cloned().unwrap_or(Value::Null));
            Ok(values)
        })?;
        self.rewrite_composite_references(database, relation, None)
    }

    fn drop_postgres_column(&mut self, database: &str, relation: &str, column: &str, if_exists: bool) -> Result<Reply, QueryError> {
        let snapshot = self.instance.engine().snapshot(self.active.as_ref()).map_err(QueryError::Transaction)?;
        let name = native_catalog::TableName { database, table: relation };
        let Some(catalog) = self.instance.find_table(&snapshot, name).map_err(QueryError::catalog)? else {
            if if_exists {
                self.notices.push(format!("relation {relation:?} does not exist, skipping"));
                return Ok(Reply::Command("ALTER TABLE", None));
            }
            return Err(QueryError::semantic("42P01", format!("relation {relation:?} does not exist")));
        };
        let postgres_source = catalog.postgres_definition.as_deref().unwrap_or(&catalog.definition);
        if crate::relation_catalog::partition_key(postgres_source).is_some_and(|(_, keys)| keys.iter().any(|key| key.contains(column))) {
            return Err(QueryError::semantic(
                "0A000",
                format!("cannot drop column {column:?} because it is part of the partition key of relation {relation:?}"),
            ));
        }
        let revised = postgres_ddl::drop_column(&catalog.definition, column).flatten()
            .ok_or_else(|| QueryError::semantic("42703", format!("column {column:?} of relation {relation:?} does not exist")))?;
        let revised_postgres = postgres_ddl::drop_column(postgres_source, column).flatten().ok_or(QueryError::Syntax)?;
        let slot = postgres_ddl::column_index(postgres_source, column)
            .ok_or_else(|| QueryError::semantic("42703", format!("column {column:?} of relation {relation:?} does not exist")))?;
        self.revise_postgres_columns(database, relation, false, revised, revised_postgres, None, |mut values, _| {
            values.remove(slot);
            Ok(values)
        })?;
        self.rewrite_composite_references(database, relation, Some(slot))?;
        self.catalog.dropped_columns.entry(relation.to_owned()).or_default().insert(column.to_owned());
        Ok(Reply::Command("ALTER TABLE", None))
    }

    fn rewrite_composite_references(&mut self, database: &str, data_type: &str, dropped: Option<usize>) -> Result<Reply, QueryError> {
        let snapshot = self.instance.engine().snapshot(self.active.as_ref()).map_err(QueryError::Transaction)?;
        let mut dependents = Vec::new();
        for catalog in self.instance.list_tables(&snapshot, database).map_err(QueryError::catalog)? {
            if catalog.name == data_type {
                continue;
            }
            let postgres = catalog.table.postgres_definition.as_deref().unwrap_or(&catalog.table.definition);
            let slots = postgres_ddl::table_column_types(postgres).unwrap_or_default().into_iter().enumerate()
                .filter_map(|(slot, (_, column_type))| {
                    if column_type == data_type {
                        return Some((slot, vec![Vec::new()]));
                    }
                    let nested = self.catalog.types.get(&column_type).and_then(|source| {
                        let paths = postgres_ddl::table_column_types(source).unwrap_or_default().into_iter().enumerate()
                            .filter_map(|(field, (_, nested_type))| (nested_type == data_type).then_some(vec![field]))
                            .collect::<Vec<_>>();
                        (!paths.is_empty()).then_some(paths)
                    })?;
                    Some((slot, nested))
                })
                .collect::<Vec<_>>();
            if !slots.is_empty() {
                dependents.push((catalog.name, catalog.table.definition.clone(), postgres.to_vec(), slots));
            }
        }
        drop(snapshot);
        for (relation, definition, postgres, slots) in dependents {
            self.revise_postgres_columns(database, &relation, false, definition, postgres, None, |mut values, _| {
                for (slot, paths) in &slots {
                    let Value::Text(bytes, text_type) = &values[*slot] else { continue };
                    let text = std::str::from_utf8(bytes).map_err(|_| QueryError::InvalidRow)?;
                    let Some(fields) = postgres_ddl::parse_composite(text) else { continue };
                    let mut fields = Some(fields);
                    for path in paths {
                        fields = rewrite_composite_path(fields.take(), path, dropped);
                    }
                    let Some(fields) = fields else { continue };
                    values[*slot] = Value::Text(
                        postgres_ddl::format_composite(&fields).into_bytes().into(),
                        *text_type,
                    );
                }
                Ok(values)
            })?;
        }
        Ok(Reply::Command("ALTER TABLE", None))
    }

    fn rename_postgres_column(&mut self, database: &str, relation: &str, column: &str, replacement: &str, if_exists: bool) -> Result<Reply, QueryError> {
        let snapshot = self.instance.engine().snapshot(self.active.as_ref()).map_err(QueryError::Transaction)?;
        let name = native_catalog::TableName { database, table: relation };
        let Some(catalog) = self.instance.find_table(&snapshot, name).map_err(QueryError::catalog)? else {
            if if_exists {
                self.notices.push(format!("relation {relation:?} does not exist, skipping"));
                return Ok(Reply::Command("ALTER TABLE", None));
            }
            return Err(QueryError::semantic("42P01", format!("relation {relation:?} does not exist")));
        };
        let postgres_source = catalog.postgres_definition.as_deref().unwrap_or(&catalog.definition);
        let revised = postgres_ddl::rename_column(&catalog.definition, column, replacement).flatten()
            .ok_or_else(|| QueryError::semantic("42703", format!("column {column:?} of relation {relation:?} does not exist")))?;
        let revised_postgres = postgres_ddl::rename_column(postgres_source, column, replacement).flatten().ok_or(QueryError::Syntax)?;
        self.revise_postgres_columns(database, relation, if_exists, revised, revised_postgres, None, |values, _| Ok(values))
    }

    fn alter_postgres_column_type(&mut self, database: &str, relation: &str, column: &str, data_type: &str, if_exists: bool) -> Result<Reply, QueryError> {
        let snapshot = self.instance.engine().snapshot(self.active.as_ref()).map_err(QueryError::Transaction)?;
        let name = native_catalog::TableName { database, table: relation };
        let Some(catalog) = self.instance.find_table(&snapshot, name).map_err(QueryError::catalog)? else {
            if if_exists {
                self.notices.push(format!("relation {relation:?} does not exist, skipping"));
                return Ok(Reply::Command("ALTER TABLE", None));
            }
            return Err(QueryError::semantic("42P01", format!("relation {relation:?} does not exist")));
        };
        let postgres_source = catalog.postgres_definition.as_deref().unwrap_or(&catalog.definition);
        let revised = postgres_ddl::alter_column_type(&catalog.definition, column, data_type, true).flatten()
            .ok_or_else(|| QueryError::semantic("42703", format!("column {column:?} of relation {relation:?} does not exist")))?;
        let revised_postgres = postgres_ddl::alter_column_type(postgres_source, column, data_type, false).flatten().ok_or(QueryError::Syntax)?;
        let slot = postgres_ddl::column_index(postgres_source, column)
            .ok_or_else(|| QueryError::semantic("42703", format!("column {column:?} of relation {relation:?} does not exist")))?;
        self.revise_postgres_columns(database, relation, if_exists, revised, revised_postgres, None, move |mut values, layout| {
            let target = layout.default(slot);
            let _ = target;
            let value = values.get(slot).cloned().unwrap_or(Value::Null);
            values[slot] = match value {
                Value::Signed(value) if data_type.eq_ignore_ascii_case("text") => Value::Text(
                    value.to_string().into_bytes().into(), layout.text_type(slot).ok_or(QueryError::InvalidRow)?,
                ),
                Value::Text(bytes, _) if matches!(data_type.to_ascii_lowercase().as_str(), "int" | "int4" | "integer" | "int8" | "bigint" | "int2" | "smallint") => {
                    Value::Signed(std::str::from_utf8(&bytes).ok().and_then(|value| value.parse().ok()).ok_or(QueryError::InvalidRow)?)
                }
                value => value,
            };
            Ok(values)
        })
    }

    fn revise_postgres_columns(
        &mut self,
        database: &str,
        relation: &str,
        if_exists: bool,
        revised: Vec<u8>,
        revised_postgres: Vec<u8>,
        duplicate: Option<&str>,
        mut transform: impl FnMut(Vec<Value>, &TableLayout) -> Result<Vec<Value>, QueryError>,
    ) -> Result<Reply, QueryError> {
        let name = native_catalog::TableName { database, table: relation };
        let snapshot = self.instance.engine().snapshot(self.active.as_ref()).map_err(QueryError::Transaction)?;
        let Some(catalog) = self.instance.find_table(&snapshot, name).map_err(QueryError::catalog)? else {
            if if_exists {
                self.notices.push(format!("relation {relation:?} does not exist, skipping"));
                return Ok(Reply::Command("ALTER TABLE", None));
            }
            return Err(QueryError::semantic("42P01", format!("relation {relation:?} does not exist")));
        };
        let parsed = parse(&revised, self.compile_settings())?;
        let Statement::Ddl { command: DdlStatement::CreateTable(table), .. } =
            parsed.classify::<QueryError>().map_err(QueryError::plan)?
        else {
            return Err(QueryError::Unsupported);
        };
        let elements = table.bind_elements_for_storage::<QueryError>(true).map_err(|error| match error {
            crate::StatementError::Unsupported => QueryError::Unsupported,
            crate::StatementError::UnknownColumn if duplicate.is_some() => QueryError::semantic(
                "42701", format!("column {:?} of relation {relation:?} already exists", duplicate.unwrap()),
            ),
            _ => QueryError::Unsupported,
        })?;
        let layout = Table::layout_for(elements.columns)?;
        let access = Access { dependencies: None, instance: &self.instance, snapshot: snapshot.clone(), database: database.as_bytes() };
        let old_table = access.table(TableReference { database: Some(database.as_bytes()), name: relation.as_bytes() })?;
        let mut rewrites = Vec::new();
        for tablet in catalog.data_tablets() {
            let pinned = self.instance.pin_table(&snapshot, tablet, &[]).map_err(QueryError::catalog)?;
            let rows = pinned.table.scan(ScanRange {
                lower: std::ops::Bound::Unbounded,
                upper: std::ops::Bound::Unbounded,
                reverse: false,
                limit: usize::MAX,
            }).map_err(|error| QueryError::catalog(native_catalog::Error::Tablet(error)))?;
            for row in rows {
                let (key, row) = row.map_err(|error| QueryError::catalog(native_catalog::Error::Tablet(error)))?;
                let values = transform(old_table.decode_values(&key, &row.value)?, &layout)?;
                let after = Table::encode_values(&layout, &values)?;
                rewrites.push(RowRewrite { tablet, key, before: row.value.to_vec(), after });
            }
        }
        self.check_ddl_access()?;
        if let Some(tx) = self.active.as_ref() {
            self.instance.revise_table_rows_in(tx, name, catalog.revision, &revised, &revised_postgres, &rewrites)
        } else {
            self.instance.revise_table_rows(name, catalog.revision, &revised, &revised_postgres, &rewrites)
        }.map_err(QueryError::catalog)?;
        Ok(Reply::Command("ALTER TABLE", None))
    }

    fn normalize_postgres_insert(&self, source: &[u8]) -> Result<Option<Vec<u8>>, QueryError> {
        let text = String::from_utf8_lossy(source);
        let lower = text.trim_start().to_ascii_lowercase();
        let Some(rest) = lower.strip_prefix("insert into ") else { return Ok(None) };
        let relation = rest.split(|character: char| character.is_whitespace() || character == '(')
            .next().ok_or(QueryError::Syntax)?.trim_matches('"');
        let snapshot = self.instance.engine().snapshot(self.active.as_ref()).map_err(QueryError::Transaction)?;
        let Some(table) = self.instance.find_table(&snapshot, native_catalog::TableName {
            database: &self.database, table: relation,
        }).map_err(QueryError::catalog)? else {
            return Ok(None);
        };
        let Some(postgres) = table.postgres_definition else { return Ok(None) };
        if postgres == table.definition { return Ok(None); }
        Ok(postgres_ddl::normalize_insert(source, &postgres))
    }

    fn normalize_postgres_composite(&self, source: &[u8]) -> Result<Option<postgres_ddl::CompositeQuery>, QueryError> {
        let text = String::from_utf8_lossy(source);
        let lower = text.to_ascii_lowercase();
        if !lower.starts_with("select ") {
            return Ok(None);
        }
        let Some(from) = lower.find(" from ").map(|from| from + 6) else { return Ok(None) };
        let relation = text[from..].trim_start().split_whitespace().next().ok_or(QueryError::Syntax)?.trim_matches('"');
        let snapshot = self.instance.engine().snapshot(self.active.as_ref()).map_err(QueryError::Transaction)?;
        let Some(table) = self.instance.find_table(&snapshot, native_catalog::TableName {
            database: &self.database, table: relation,
        }).map_err(QueryError::catalog)? else {
            return Ok(None);
        };
        let postgres = table.postgres_definition.as_deref().unwrap_or(&table.definition);
        Ok(postgres_ddl::normalize_composite(source, postgres, |name| {
            if let Some(table) = self.instance.find_table(&snapshot, native_catalog::TableName {
                database: &self.database, table: name,
            }).ok().flatten() {
                let source = table.postgres_definition.as_deref().unwrap_or(&table.definition);
                return postgres_ddl::table_column_types(source).map(|fields| fields.into_iter().map(|(name, data_type)| {
                    postgres_ddl::CompositeField { name, data_type }
                }).collect());
            }
            self.catalog.views.get(name).map(|query| {
                let select = query.to_ascii_lowercase();
                let list = select.strip_prefix("select ").and_then(|rest| rest.split(" from ").next()).unwrap_or(select.as_str());
                list.split(',').map(|expression| {
                    let expression = expression.trim();
                    let name = expression.rsplit_once(" as ").map(|(_, name)| name.trim().trim_matches('"').to_owned())
                        .unwrap_or_else(|| expression.to_owned()).to_owned();
                    postgres_ddl::CompositeField { name, data_type: "text".to_owned() }
                }).collect()
            }).or_else(|| self.catalog.types.get(name).and_then(|source| {
                postgres_ddl::table_column_types(source).map(|fields| fields.into_iter().map(|(name, data_type)| {
                    postgres_ddl::CompositeField { name, data_type }
                }).collect())
            }))
        }))
    }

    fn prepare_temporary_tables(&mut self, source: &[u8]) -> Option<Vec<u8>> {
        let text = std::str::from_utf8(source).ok()?;
        let lower = text.to_ascii_lowercase();
        let mut retire = Vec::new();
        for prefix in ["create temp table ", "create temporary table "] {
            if let Some(rest) = lower.strip_prefix(prefix) {
                let rest = rest.strip_prefix("if not exists ").unwrap_or(rest);
                let name = rest.split(|character: char| character.is_whitespace() || character == '(').next()?.trim_matches('"');
                if !name.is_empty() {
                    self.catalog.temporary_tables.insert(name.to_owned(), format!("__pg_temp_{}_{name}", self.client_id));
                }
            }
        }
        if let Some(rest) = lower.strip_prefix("alter table ") {
            let rest = rest.trim_start_matches("only ");
            if let Some((relation, replacement)) = rest.split_once(" rename to ") {
                let relation = relation.trim().trim_matches('"');
                let replacement = replacement.trim().trim_matches('"');
                if self.catalog.temporary_tables.contains_key(relation) {
                    retire.push(relation.to_owned());
                    self.catalog.temporary_tables.insert(replacement.to_owned(), format!("__pg_temp_{}_{replacement}", self.client_id));
                }
            }
        }
        if let Some(rest) = lower.strip_prefix("drop table ") {
            let rest = rest.strip_prefix("if exists ").unwrap_or(rest);
            for name in rest.split(',') {
                let name = name.split_whitespace().next().unwrap_or("").trim_matches('"');
                retire.push(name.to_owned());
            }
        }
        if self.catalog.temporary_tables.is_empty() {
            return None;
        }
        let mut output = Vec::with_capacity(source.len());
        let mut index = 0usize;
        let mut quote = None;
        while index < source.len() {
            let byte = source[index];
            if let Some(delimiter) = quote {
                if delimiter == b'\'' {
                    output.push(byte);
                    index += 1;
                    if byte == delimiter {
                        quote = None;
                    }
                    continue;
                }
                if byte.is_ascii_alphabetic() || byte == b'_' {
                    let end = source[index..].iter().position(|byte| !byte.is_ascii_alphanumeric() && *byte != b'_')
                        .map_or(source.len(), |offset| index + offset);
                    let name = std::str::from_utf8(&source[index..end]).ok()?;
                    if let Some(physical) = self.catalog.temporary_tables.get(name) {
                        output.extend_from_slice(physical.as_bytes());
                    } else {
                        output.extend_from_slice(&source[index..end]);
                    }
                    index = end;
                    continue;
                }
                output.push(byte);
                index += 1;
                if byte == delimiter {
                    quote = None;
                }
                continue;
            }
            if matches!(byte, b'\'' | b'"' | b'`') {
                quote = Some(byte);
                output.push(byte);
                index += 1;
                continue;
            }
            if byte.is_ascii_alphabetic() || byte == b'_' {
                let end = source[index..].iter().position(|byte| !byte.is_ascii_alphanumeric() && *byte != b'_')
                    .map_or(source.len(), |offset| index + offset);
                let name = std::str::from_utf8(&source[index..end]).ok()?;
                if let Some(physical) = self.catalog.temporary_tables.get(name) {
                    output.extend_from_slice(physical.as_bytes());
                } else {
                    output.extend_from_slice(&source[index..end]);
                }
                index = end;
                continue;
            }
            output.push(byte);
            index += 1;
        }
        for name in retire {
            self.catalog.temporary_tables.remove(&name);
        }
        Some(output)
    }

    fn execute_before_update_triggers(&mut self, source: &[u8]) -> Result<(), QueryError> {
        let text = String::from_utf8_lossy(source);
        let lower = text.to_ascii_lowercase();
        let Some(rest) = lower.strip_prefix("update ") else { return Ok(()) };
        let relation = rest.split_whitespace().next().ok_or(QueryError::Syntax)?;
        let Some(function) = self.catalog.triggers.get(relation) else { return Ok(()) };
        let Some(target) = self.functions.get(function).and_then(|function| function.trigger_target.clone()) else {
            return Ok(());
        };
        let filter = lower.split_once(" where ").map(|(_, filter)| format!(" where {filter}")).unwrap_or_default();
        let query = format!("select * from {relation}{filter}");
        let mut rows = Vec::new();
        self.execute_query(query.as_bytes(), None, false, &mut |_, batch| {
            rows.extend(batch);
            Ok(())
        })?;
        for row in rows {
            let fields = row.iter().map(|value| match value {
                Value::Null => Ok(None),
                Value::Signed(value) => Ok(Some(value.to_string())),
                Value::Unsigned(value) => Ok(Some(value.to_string())),
                Value::Float32(value) => Ok(Some(value.to_string())),
                Value::Float64(value) => Ok(Some(value.to_string())),
                Value::Decimal(value) => Ok(Some(value.to_sql_text())),
                Value::Text(bytes, _) => Ok(Some(std::str::from_utf8(bytes).map_err(|_| QueryError::InvalidRow)?.to_owned())),
                _ => Err(QueryError::Unsupported),
            }).collect::<Result<Vec<_>, QueryError>>()?;
            let composite = postgres_ddl::format_composite(&fields).replace('\'', "''");
            let insert = format!("insert into {target} values ('{composite}')");
            self.execute_query(insert.as_bytes(), None, false, &mut |_, _| Ok(()))?;
        }
        Ok(())
    }

    fn rename_postgres_table(&mut self, database: &str, relation: &str, replacement: &str, if_exists: bool) -> Result<Reply, QueryError> {
        let snapshot = self.instance.engine().snapshot(self.active.as_ref()).map_err(QueryError::Transaction)?;
        if let Some(view) = self.catalog.views.remove(relation) {
            if self.current_role.is_some() {
                self.catalog.views.insert(relation.to_owned(), view);
                return Err(QueryError::semantic("42501", format!("must be owner of table {relation}")));
            }
            self.catalog.views.insert(replacement.to_owned(), view);
            return Ok(Reply::Command("ALTER TABLE", None));
        }
        let name = native_catalog::TableName { database, table: relation };
        let exists = self.instance.find_table(&snapshot, name).map_err(QueryError::catalog)?.is_some();
        if !exists {
            if if_exists {
                self.notices.push(format!("relation {relation:?} does not exist, skipping"));
                return Ok(Reply::Command("ALTER TABLE", None));
            }
            return Err(QueryError::semantic("42P01", format!("relation {relation:?} does not exist")));
        }
        self.check_ddl_access()?;
        if self.current_role.is_some() {
            return Err(QueryError::semantic("42501", format!("must be owner of table {relation}")));
        }
        let target = native_catalog::TableName { database, table: replacement };
        let result = if let Some(tx) = self.active.as_ref() {
            self.instance.rename_table_in(tx, name, target)
        } else {
            self.instance.rename_table(name, target)
        };
        result.map_err(|error| match error {
            native_catalog::Error::TableExists => QueryError::semantic(
                "42P07", format!("relation {replacement:?} already exists"),
            ),
            error => QueryError::catalog(error),
        })?;
        self.catalog.rename_relation(relation, replacement);
        Ok(Reply::Command("ALTER TABLE", None))
    }

    fn track_create_table(&mut self, source: &[u8]) -> Result<(), QueryError> {
        let text = std::str::from_utf8(source).map_err(|_| QueryError::Syntax)?;
        let lower = text.to_ascii_lowercase();
        if lower.starts_with("create ") && lower.contains(" table ") {
            let rest = lower.split_once(" table ").map(|part| part.1).unwrap_or("").trim_start();
            let rest = rest.strip_prefix("if not exists ").unwrap_or(rest);
            let name = rest.split(|character: char| character.is_whitespace() || character == '(').next().unwrap_or("").trim_matches('"');
            if !name.is_empty() {
                let mut constraints = self.catalog.check_constraints.get(name).cloned().unwrap_or_default();
                if let Some(parent) = postgres_ddl::inheritance_parent(source) {
                    let inherited = self.catalog.check_constraints.get(&parent).cloned().unwrap_or_default();
                    constraints.extend(inherited.into_iter().filter(|constraint| !constraint.definition.ends_with("NO INHERIT")).map(|mut constraint| {
                        constraint.local = false;
                        constraint.inherited += 1;
                        constraint
                    }));
                    let snapshot = self.instance.engine().snapshot(self.active.as_ref()).map_err(QueryError::Transaction)?;
                    if let Some(parent_table) = self.instance.find_table(&snapshot, native_catalog::TableName {
                        database: &self.database, table: &parent,
                    }).map_err(QueryError::catalog)? {
                        let parent_source = parent_table.postgres_definition.as_deref().unwrap_or(&parent_table.definition);
                        let parent_columns = postgres_ddl::table_column_types(parent_source).unwrap_or_default();
                        let child_columns = postgres_ddl::table_column_types(source).unwrap_or_default();
                        for (column, _) in child_columns {
                            if parent_columns.iter().any(|(parent_column, _)| parent_column == &column) {
                                self.notices.push(format!("merging column {column:?} with inherited definition"));
                            }
                        }
                    }
                }
                for mut constraint in check_constraints(source, name) {
                    if constraints.iter().any(|existing| existing.name == constraint.name) {
                        self.notices.push(format!("merging constraint {:?} with inherited definition", constraint.name));
                        if let Some(existing) = constraints.iter_mut().find(|existing| existing.name == constraint.name) {
                            existing.local = false;
                            existing.inherited = existing.inherited.max(1);
                        }
                    } else {
                    constraint.local = true;
                        constraints.push(constraint);
                    }
                }
                self.catalog.check_constraints.insert(name.to_owned(), constraints);
            }
        }
        Ok(())
    }

    fn check_ddl_access(&mut self) -> Result<(), QueryError> {
        // A read-only transaction opened by autocommit=0 ends at the DDL boundary.
        // Explicit blocks retain their savepoints and transaction access mode.
        let read_only = self.active.as_ref().map_or_else(
            || self.next.read_only.unwrap_or(self.read_only()), Transaction::is_read_only);
        if read_only {
            if self.active.is_some() && !self.explicit_block && !self.autocommit() {
                self.transaction(TransactionCommand::Rollback)?;
            }
            self.next = TransactionOverrides::default();
            return Err(QueryError::Transaction(engine::TransactionError::ReadOnly));
        }
        Ok(())
    }

    fn update_global(&self, changes: &[(Key, Option<Input>)]) -> Result<(), QueryError> {
        self.config.update(changes).map_err(|error| QueryError::Configuration(Arc::new(error)))
    }

    fn set_session(&mut self, variable: VariableAssignment<'_>) -> Result<(), QueryError> {
        if variable.name.eq_ignore_ascii_case(b"client_min_messages") {
            return self.set_message_level(variable.value);
        }
        let key = Key::named(variable.name).filter(|key| key.session()).ok_or(QueryError::UnknownVariable)?;
        key.require_writable(true).map_err(|error| QueryError::Configuration(Arc::new(error)))?;
        let value = match setting_input(variable.value)? {
            Some(input) => input.parse(key).map_err(|error| QueryError::Configuration(Arc::new(error)))?,
            None => self.config.snapshot().effective.get(key).clone(),
        };
        self.set_session_value(key, value)
    }

    fn set_session_value(&mut self, key: Key, value: Setting) -> Result<(), QueryError> {
        if key == Key::AUTOCOMMIT && value == Setting::Bool(true) && !self.autocommit() {
            self.transaction(TransactionCommand::Commit)?;
        }
        if let (Key::TRANSACTION_ISOLATION, Setting::Isolation(isolation)) = (key, &value) {
            if let Some(tx) = self.active.as_mut() {
                self.instance.engine().update_idle_isolation(tx, transaction_isolation(*isolation))
                    .map_err(QueryError::Transaction)?;
            }
        }
        self.settings.set(key, value);
        Ok(())
    }

    fn autocommit(&self) -> bool {
        self.settings.boolean(Key::AUTOCOMMIT)
    }

    fn isolation(&self) -> Isolation {
        transaction_isolation(self.settings.isolation())
    }

    fn read_only(&self) -> bool {
        self.settings.boolean(Key::TRANSACTION_READ_ONLY)
    }

    fn emit_settings(
        &self,
        (columns, rows): SettingsResult,
        emit: &mut impl FnMut(&[crate::SelectColumn], Vec<Vec<Value>>) -> Result<(), QueryError>,
    ) -> Result<Reply, QueryError> {
        emit(&columns, rows)?;
        Ok(Reply::Rows)
    }

    fn read_variables(&self, projections: Vec<VariableProjection<'_>>, has_row: bool)
        -> Result<SettingsResult, QueryError>
    {
        let snapshot = self.config.snapshot();
        let mut columns = Vec::with_capacity(projections.len());
        let mut row = Vec::with_capacity(projections.len());
        for projection in projections {
            let value = match projection.value.ok_or(QueryError::Unsupported)? {
                SessionValue::Version => sql_value(snapshot.effective.get(Key::VERSION)),
                SessionValue::VersionComment => sql_value(snapshot.effective.get(Key::VERSION_COMMENT)),
                SessionValue::GlobalVariable(name) => {
                    sql_value(snapshot.effective.get(Key::named(name).filter(|key| key.global()).ok_or(QueryError::UnknownVariable)?))
                }
                SessionValue::Variable(name, scope) => {
                    let key = Key::named(name).ok_or(QueryError::UnknownVariable)?;
                    match self.settings.get(key) {
                        Some(value) => sql_value(value),
                        None if scope == VariableScope::Session => return Err(QueryError::UnknownVariable),
                        None => sql_value(snapshot.effective.get(key)),
                    }
                },
            };
            columns.push(settings_view::column(projection.name.ok_or(QueryError::Unsupported)?, &value));
            row.push(value);
        }
        Ok((columns, if has_row { vec![row] } else { Vec::new() }))
    }

    fn show_variables(&self, scope: VariableScope, like: Option<(&[u8], &[u8])>)
        -> Result<SettingsResult, QueryError>
    {
        let snapshot = self.config.snapshot();
        let mut rows = Vec::new();
        for key in Key::all().filter(|key| scope != VariableScope::Global || key.global()) {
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
            rows.push(vec![settings_view::text(key.name()), settings_view::text(value.to_string())]);
        }
        let text = settings_view::text("");
        Ok((vec![
            settings_view::column(b"Variable_name", &text),
            settings_view::column(b"Value", &text),
        ], rows))
    }

    fn set_transaction(&mut self, settings: TransactionSetting) -> Result<(), QueryError> {
        let read_only = match settings.access {
            TransactionAccess::Default => None,
            TransactionAccess::ReadOnly => Some(true),
            TransactionAccess::ReadWrite => Some(false),
        };
        let isolation = match settings.isolation {
            TransactionIsolation::Default => None,
            TransactionIsolation::ReadCommitted => Some(Isolation::ReadCommitted),
            TransactionIsolation::RepeatableRead => Some(Isolation::RepeatableRead),
            _ => return Err(QueryError::Unsupported),
        };
        match settings.scope {
            VariableScope::Session => {
                if let Some(isolation) = isolation {
                    self.set_session_value(Key::TRANSACTION_ISOLATION, Setting::Isolation(config_isolation(isolation)))?;
                }
                if let Some(read_only) = read_only {
                    self.settings.set(Key::TRANSACTION_READ_ONLY, Setting::Bool(read_only));
                }
            }
            VariableScope::Default if self.active.is_none() => {
                self.next.isolation = isolation.or(self.next.isolation);
                self.next.read_only = read_only.or(self.next.read_only);
            }
            VariableScope::Default => return Err(QueryError::ActiveTransaction),
            VariableScope::Global => {
                let mut changes = Vec::new();
                if let Some(isolation) = isolation {
                    changes.push((Key::TRANSACTION_ISOLATION, Some(Input::Text(config_isolation(isolation).name().to_owned()))));
                }
                if let Some(read_only) = read_only {
                    changes.push((Key::TRANSACTION_READ_ONLY, Some(Input::Text(read_only.to_string()))));
                }
                self.update_global(&changes)?;
            }
        }
        Ok(())
    }

    fn begin(&mut self) -> Result<(), QueryError> {
        self.active = Some(self.begin_transaction(true)?);
        Ok(())
    }

    fn begin_transaction(&mut self, explicit: bool) -> Result<Transaction, QueryError> {
        let isolation = self.next.isolation.unwrap_or(self.isolation());
        let read_only = self.next.read_only.unwrap_or(self.read_only());
        let deadline = self.timeout(b"ob_trx_timeout").and_then(|timeout| Instant::now().checked_add(timeout));
        let tx = self.instance.engine().begin_client_transaction(
            isolation, read_only, deadline, self.client_id, explicit,
        ).map_err(QueryError::Transaction)?;
        self.next = TransactionOverrides::default();
        Ok(tx)
    }

    fn savepoint(&mut self, command: SavepointCommand<'_>) -> Result<(), QueryError> {
        let instance = self.instance.clone();
        let engine = instance.engine();
        let result = match command {
            SavepointCommand::Create(name) => {
                if self.active.is_none() && !self.autocommit() {
                    self.begin()?;
                }
                match self.active.as_ref() {
                    Some(tx) => engine.savepoint_named(tx, name),
                    None => Ok(()),
                }
            }
            SavepointCommand::Rollback(name) => self
                .active
                .as_ref()
                .ok_or(engine::TransactionError::InvalidSavepoint)
                .and_then(|tx| engine.rollback_to_named(tx, name)),
            SavepointCommand::Release(name) => self
                .active
                .as_ref()
                .ok_or(engine::TransactionError::InvalidSavepoint)
                .and_then(|tx| engine.release_savepoint_named(tx, name)),
        };
        result.map_err(QueryError::Transaction)
    }

    fn transaction(&mut self, command: TransactionCommand) -> Result<(), QueryError> {
        self.explicit_block = false;
        let engine = self.instance.engine();
        if let Some(tx) = self.active.take() {
            let result = if matches!(command, TransactionCommand::Rollback) {
                engine.abort(&tx).map_err(QueryError::Transaction)
            } else {
                self.instance.commit_client(&tx).map_err(QueryError::catalog)
            };
            if let Some((role, level)) = self.control_before.take() {
                if result.is_err() || matches!(command, TransactionCommand::Rollback) {
                    self.current_role = role;
                    self.message_level = level;
                }
            }
            if let Err(error) = result {
                let _ = engine.abort(&tx);
                return Err(error);
            }
        }
        if matches!(command, TransactionCommand::Begin) {
            self.begin()?;
        }
        Ok(())
    }
}

fn collect_partition_children(
    available: &[native_catalog::relation::CatalogTable],
    parent: &str,
    output: &mut Vec<String>,
) {
    for catalog in available {
        let Some(source) = &catalog.table.postgres_definition else { continue };
        if partition::parent_name(source).as_deref() != Some(parent) {
            continue;
        }
        if output.contains(&catalog.name) {
            continue;
        }
        collect_partition_children(available, &catalog.name, output);
        output.push(catalog.name.clone());
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if let Some(tx) = self.active.take() {
            let _ = self.instance.engine().abort(&tx);
        }
        for table in self.catalog.temporary_tables.values() {
            let _ = self.instance.drop_table(native_catalog::TableName { database: &self.database, table });
        }
    }
}

fn relation_error(error: QueryError, source: &[u8]) -> QueryError {
    if !matches!(error, QueryError::UnknownTable | QueryError::Catalog(_)) {
        return error;
    }
    if matches!(&error, QueryError::Catalog(failure) if !matches!(**failure, native_catalog::Error::TableNotFound)) {
        return error;
    }
    let Ok(text) = std::str::from_utf8(source) else { return error };
    let lower = text.to_ascii_lowercase();
    let Some(from) = lower.find(" from ") else { return error };
    let relation = text[from + 6..].trim_start().split_whitespace().next().unwrap_or("").trim_matches('"');
    if relation.is_empty() {
        return error;
    }
    QueryError::semantic("42P01", format!("relation {relation:?} does not exist")).positioned(from + 7)
}

fn check_constraints(source: &[u8], table: &str) -> Vec<postgres_catalog::CheckConstraint> {
    let mut result = Vec::new();
    for element in postgres_ddl::table_elements(source).unwrap_or_default() {
        let lower = element.to_ascii_lowercase();
        let Some(check) = lower.find("check") else { continue };
        let name = lower.split_once("constraint ").map(|(_, tail)| {
            tail.split_whitespace().next().unwrap_or("").trim_matches('"').to_owned()
        }).filter(|name| !name.is_empty()).unwrap_or_else(|| {
            let first = lower.split_whitespace().next().unwrap_or("check");
            if matches!(first, "check" | "constraint") { format!("{table}_check") } else { format!("{table}_{first}_check") }
        });
        let mut definition = element[check..].trim().to_owned();
        for suffix in [" no inherit", " not valid"] {
            if definition.to_ascii_lowercase().ends_with(suffix) {
                definition.truncate(definition.len() - suffix.len());
            }
        }
        result.push(postgres_catalog::CheckConstraint {
            name, definition: format!("CHECK {}", definition["check".len()..].trim()),
            local: true, inherited: 0, validated: !lower.contains("not valid"),
        });
    }
    let mut seen = HashMap::new();
    for constraint in &mut result {
        let count = seen.entry(constraint.name.clone()).or_insert(0usize);
        if *count > 0 {
            constraint.name = format!("{}_{count}", constraint.name);
        }
        *count += 1;
    }
    result
}

fn rewrite_composite_path(
    fields: Option<Vec<Option<String>>>,
    path: &[usize],
    dropped: Option<usize>,
) -> Option<Vec<Option<String>>> {
    let mut fields = fields?;
    let Some((&field, nested)) = path.split_first() else {
        if let Some(dropped) = dropped {
            if dropped < fields.len() {
                fields.remove(dropped);
            }
        } else {
            fields.push(None);
        }
        return Some(fields);
    };
    let value = fields.get_mut(field)?.as_mut()?;
    let nested_fields = rewrite_composite_path(postgres_ddl::parse_composite(value), nested, dropped)?;
    *value = postgres_ddl::format_composite(&nested_fields);
    Some(fields)
}

fn transaction_isolation(isolation: ConfigIsolation) -> Isolation {
    match isolation {
        ConfigIsolation::ReadCommitted => Isolation::ReadCommitted,
        ConfigIsolation::RepeatableRead => Isolation::RepeatableRead,
    }
}

fn config_isolation(isolation: Isolation) -> ConfigIsolation {
    match isolation {
        Isolation::ReadCommitted => ConfigIsolation::ReadCommitted,
        Isolation::RepeatableRead => ConfigIsolation::RepeatableRead,
    }
}

fn setting_input(value: VariableValue<'_>) -> Result<Option<Input>, QueryError> {
    let text = match value {
        VariableValue::Default => return Ok(None),
        VariableValue::Null => return Ok(Some(Input::Null)),
        VariableValue::Integer(value) => value.to_string(),
        VariableValue::Text(value) => std::str::from_utf8(value)
            .map_err(|_| QueryError::Unsupported)?.to_owned(),
        VariableValue::Decimal { text, negative } => {
            let text = std::str::from_utf8(text).map_err(|_| QueryError::Unsupported)?;
            if negative { format!("-{text}") } else { text.to_owned() }
        }
        VariableValue::Invalid => return Err(QueryError::Unsupported),
    };
    Ok(Some(Input::Text(text)))
}

fn sql_value(value: &Setting) -> Value {
    match value {
        Setting::Null => Value::Null,
        Setting::Signed(value) => Value::Signed(*value),
        Setting::Decimal(value) => Value::Decimal(Arc::new(
            Decimal::from_sql_text(value.as_bytes()).expect("validated variable decimal"),
        )),
        Setting::Bool(value) => Value::Signed(i64::from(*value)),
        Setting::Integer(value) | Setting::DurationMicros(value) => {
            i64::try_from(*value).map_or(Value::Unsigned(*value), Value::Signed)
        }
        Setting::Text(value) => settings_view::text(value.as_bytes()),
        other => settings_view::text(other.to_string()),
    }
}

fn matches_pattern(name: &[u8], pattern: &[u8], escape: &[u8]) -> Result<bool, QueryError> {
    let escape = match escape {
        [] => None,
        [byte] => Some(*byte),
        _ => return Err(QueryError::Unsupported),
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
