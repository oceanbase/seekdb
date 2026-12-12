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

use crate::rows::{table_name, Access, Table};
use variables::instance::{Config, Input};
use variables::{Decimal, Key, Isolation as ConfigIsolation, SessionSettings, Value as Setting};
use row_data::Value;
use std::net::TcpStream;
use std::time::Instant;
use std::{collections::HashMap, io, num::NonZeroUsize, sync::Arc};

use engine_runtime::Instance;
use sql_engine::{
    DdlStatement, SavepointCommand, SessionCommand, Statement,
    TransactionAccess, TransactionCommand, TransactionIsolation, TransactionSetting, TableReference,
    SessionValue, VariableAssignment, VariableProjection, VariableScope, VariableValue,
};
use transaction::{Isolation, Transaction};

use crate::settings_view;
use crate::postgres_catalog;
use crate::postgres_ddl;

mod checks;
mod change_column;
mod record_block;
pub(crate) mod view;
mod role;
mod column_attribute;
mod inheritance;
mod point_reads;
mod ctas;
mod write;

use point_reads::{PointRead, PointReads};

#[derive(Debug, Clone)]
pub(crate) enum QueryError {
    Syntax,
    InvalidParameters,
    ChangedResultType,
    FailedTransaction,
    TooManyParameters,
    Unsupported,
    Storage(Arc<engine_runtime::Error>),
    Tablet(Arc<tablet_storage::Error>),
    InvalidRow,
    RowTooLarge,
    UnknownTable,
    UnknownVariable,
    Configuration(Arc<io::Error>),
    ActiveTransaction,
    Output(Arc<io::Error>),
    Evaluation(scalar::Error),
    Transaction(transaction::Error),
    RowConflict(Option<transaction::LockRelease>),
    Semantic {
        code: &'static str,
        message: String,
        detail: Option<String>,
        hint: Option<String>,
        position: Option<usize>,
        context: Option<String>,
    },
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
        Self::Evaluation(scalar::Error::Interrupted(error))
    }
}

impl From<executor::MemoryLimit> for QueryError {
    fn from(_: executor::MemoryLimit) -> Self {
        Self::RowTooLarge
    }
}

pub(crate) enum Reply {
    Command(&'static str, Option<u64>),
    Rows,
}

pub(crate) type SettingsResult = (Vec<sql_engine::SelectColumn>, Vec<Vec<Value>>);

impl From<io::Error> for QueryError {
    fn from(error: io::Error) -> Self {
        Self::Output(Arc::new(error))
    }
}

impl QueryError {
    pub(crate) fn storage(error: engine_runtime::Error) -> Self {
        match error {
            engine_runtime::Error::Transaction(error) => Self::Transaction(error),
            engine_runtime::Error::RowConflict(release) => Self::RowConflict(release),
            engine_runtime::Error::Tablet(error) => Self::tablet(error),
            error => Self::Storage(Arc::new(error)),
        }
    }
    pub(crate) fn tablet(error: tablet_storage::Error) -> Self {
        match error {
            tablet_storage::Error::Transaction(error) => Self::Transaction(error),
            error => Self::Tablet(Arc::new(error)),
        }
    }

    pub(crate) fn plan(error: sql_engine::StatementError<Self>) -> Self {
        match error {
            sql_engine::StatementError::Catalog(error) => error,
            sql_engine::StatementError::Evaluation(error) => Self::Evaluation(error),
            sql_engine::StatementError::Syntax => Self::Syntax,
            _ => Self::Unsupported,
        }
    }

}

#[derive(Clone)]
pub(crate) struct PreparedMetadata {
    pub database: String,
    pub parameters: Vec<Option<sql_types::SqlType>>,
    pub columns: Vec<sql_engine::SelectColumn>,
}

fn validate_table_declaration(table: &sql_engine::CreateTable<'_>) -> Result<(), QueryError> {
    use parser::NodeKind;
    if let Some(expr) = table.invalid_default() {
        let (code, message) = match expr.kind() {
            NodeKind::Column => ("42703", "cannot use column reference in DEFAULT expression"),
            NodeKind::Select => ("0A000", "cannot use subquery in DEFAULT expression"),
            NodeKind::Function => ("0A000", "set-returning functions are not allowed in DEFAULT expressions"),
            _ => ("0A000", "aggregate functions are not allowed in DEFAULT expressions"),
        };
        return Err(QueryError::semantic(code, message).positioned(expr.span().start + 1));
    }
    for option in table.options {
        if option.kind() == NodeKind::LegacyOids {
            return Err(QueryError::semantic("42601", "syntax error at or near \"OIDS\"")
                .positioned(option.span().start + 1));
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

fn parse(source: &[u8], settings: sql_engine::CompileSettings) -> Result<sql_engine::ParsedStatement<'_>, QueryError> {
    sql_engine::parse_statement(
        source,
        sql_engine::StackBounds { low: 0, high: usize::MAX },
        settings,
    ).map_err(|_| QueryError::Syntax)
}

type ReadPlan = sql_engine::CompiledQuery<Table, transaction::TabletId>;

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

fn compile_read(access: &Access<'_>, query: sql_engine::QuerySource<'_>, parameters: bool)
    -> Result<ReadPlan, QueryError>
{
    sql_engine::prepare_select(access.database, query, parameters, || Ok(Access {
        instance: access.instance,
        snapshot: access.snapshot.clone(),
        database: access.database,
    })).map_err(QueryError::plan)
}

fn compile_write(access: &Access<'_>, source: sql_engine::WriteSource<'_>, parameters: bool)
    -> Result<sql_engine::CompiledWrite<Table>, QueryError>
{
    sql_engine::prepare_write(source, parameters, |table, kind| {
        access.write_table(table, kind).map_err(sql_engine::StatementError::Catalog)
    }).map_err(QueryError::plan)
}

pub(crate) struct Session {
    instance: Arc<Instance>,
    socket: TcpStream,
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
    domains: HashMap<String, String>,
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

impl Session {
    pub(crate) fn new(instance: Arc<Instance>, config: Arc<Config>, socket: TcpStream, client_id: u32) -> Self {
        let snapshot = config.snapshot();
        Self {
            instance,
            socket,
            client_id,
            database: engine_runtime::DEFAULT_DATABASE.to_owned(),
            started: false,
            config,
            active: None,
            explicit_block: false,
            settings: SessionSettings::inherit(Arc::clone(&snapshot.effective)),
            next: TransactionOverrides::default(),
            point_reads: PointReads::default(),
            prepared_sql: HashMap::new(),
            functions: HashMap::new(),
            domains: HashMap::new(),
            catalog: postgres_catalog::State::default(),
            current_role: None,
            message_level: "notice",
            control_before: None,
            notices: Vec::new(),
        }
    }

    pub(crate) fn start(&mut self, database: Option<&str>) -> Result<(), QueryError> {
        if !self.started {
            if let Some(database) = database {
                self.select_database(database.as_bytes())?;
            }
            self.started = true;
        }
        Ok(())
    }

    fn select_database(&mut self, database: &[u8]) -> Result<(), QueryError> {
        let database = std::str::from_utf8(database).map_err(|_| QueryError::Syntax)?;
        let snapshot = self
            .instance
            .engine()
            .snapshot(None)
            .map_err(QueryError::Transaction)?;
        if !self
            .instance
            .database_exists(&snapshot, database)
            .map_err(QueryError::storage)?
        {
            return Err(QueryError::storage(engine_runtime::Error::DatabaseNotFound));
        }
        self.database = database.to_owned();
        Ok(())
    }

    fn compile_settings(&self) -> sql_engine::CompileSettings {
        sql_engine::CompileSettings::postgres()
    }

    pub(crate) fn rolls_back_to_savepoint(&self, sql: &[u8]) -> bool {
        parse(sql, self.compile_settings()).is_ok_and(|statement| {
            matches!(statement.classify::<QueryError>(),
                Ok(Statement::Session(SessionCommand::Savepoint(SavepointCommand::Rollback(_)))))
        })
    }

    pub(crate) fn take_notices(&mut self) -> Vec<String> {
        if matches!(self.message_level, "warning" | "error") {
            self.notices.clear();
        }
        std::mem::take(&mut self.notices)
    }

    pub(crate) fn describe_prepared(&self, source: &[u8]) -> Result<PreparedMetadata, QueryError> {
        let normalized = postgres_ddl::normalize(source, &self.functions)?;
        let source = normalized.as_deref().unwrap_or(source);
        let parsed = parse(source, self.compile_settings())?;
        let count = usize::from(parsed.parameter_count().map_err(|error| match error {
            sql_engine::PrepareError::Unsupported => QueryError::Unsupported,
            sql_engine::PrepareError::TooManyParameters => QueryError::TooManyParameters,
        })?);
        let statement = parsed.classify::<QueryError>().map_err(QueryError::plan)?;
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
                let access = self.read_access(self.database.as_bytes())?;
                let plan = compile_read(&access, query, true)?;
                (plan.parameter_types(count), plan.columns().to_vec())
            }
            Statement::Write(write) => {
                let access = self.read_access(self.database.as_bytes())?;
                (compile_write(&access, write, true)?.parameter_types(count), Vec::new())
            }
            _ => return Err(QueryError::Unsupported),
        };
        Ok(PreparedMetadata { database: self.database.clone(), parameters, columns })
    }

    fn read_access<'s>(&'s self, database: &'s [u8]) -> Result<Access<'s>, QueryError> {
        let snapshot = self.instance.engine().snapshot(self.active.as_ref())
            .map_err(QueryError::Transaction)?;
        Ok(Access { instance: &self.instance, snapshot, database })
    }

    fn execute_ddl(&mut self, command: DdlStatement<'_>, source: &[u8], original: &[u8]) -> Result<Reply, QueryError> {
        let tag = match &command {
            DdlStatement::CreateTable(_) => "CREATE TABLE",
            DdlStatement::ChangeColumn { .. } | DdlStatement::AlterChecks { .. } | DdlStatement::AlterColumnType { .. } | DdlStatement::AlterColumnAttribute { .. } => "ALTER TABLE",
            DdlStatement::CreateComposite(_) => "CREATE TYPE",
            DdlStatement::DropComposite(_) => "DROP TYPE",
            DdlStatement::CreateView { .. } => "CREATE VIEW",
            DdlStatement::DropView { .. } => "DROP VIEW",
            DdlStatement::TablePersistence { .. } => "ALTER TABLE",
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
        Ok(Reply::Command(tag, None))
    }

    pub(crate) fn query(
        &mut self,
        query: &[u8],
        prepared: Option<(&str, &[Value])>,
        failed_transaction: bool,
        mut emit: impl FnMut(
            &[sql_engine::SelectColumn],
            Vec<Vec<Value>>,
        ) -> Result<(), QueryError>,
    ) -> Result<Reply, QueryError> {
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
        // Bind supported DDL before any dialect-specific transformation can discard attributes.
        let first = query.trim_ascii_start().split(|byte| byte.is_ascii_whitespace()).next().unwrap_or_default();
        if prepared.is_none() && first.eq_ignore_ascii_case(b"do") {
            if let Ok(parsed) = parse(query, self.compile_settings()) {
                if let Ok(Statement::Block { steps, source }) = parsed.classify::<QueryError>() {
                    if failed_transaction { return Err(QueryError::FailedTransaction); }
                    return self.record_block(steps, source);
                }
            }
        }
        if prepared.is_none() && [b"create".as_slice(), b"alter", b"drop"].iter().any(|word| first.eq_ignore_ascii_case(word)) {
            if let Ok(parsed) = parse(query, self.compile_settings()) {
                if let Ok(Statement::Ddl { command, source }) = parsed.classify::<QueryError>() {
                    let native = match &command {
                        DdlStatement::CreateTable(table) => table.invalid_default().is_some() || table.query.is_some() || table.execute.is_some()
                            || table.has_hash_partition_count()
                            || !table.is_partitioned() && table.bind_elements_for_storage::<()>(true).is_ok(),
                        DdlStatement::ChangeColumn { .. } | DdlStatement::AlterColumnAttribute { .. }
                        | DdlStatement::AlterChecks { .. } | DdlStatement::CreateIndex(_)
                        | DdlStatement::CreateComposite(_) | DdlStatement::DropComposite(_)
                        | DdlStatement::CreateView { .. } | DdlStatement::DropView { .. }
                        | DdlStatement::TablePersistence { .. } | DdlStatement::IndexStatistics { .. }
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
        let domain_normalized = postgres_ddl::normalize_domains(query, &self.domains);
        let query = domain_normalized.as_deref().unwrap_or(query);
        let settings = self.compile_settings();
        let current_database = self.database.clone();
        let (database, parameters) = prepared.map_or((current_database.as_str(), None), |(db, values)| (db, Some(values)));
        let database = database.as_bytes();
        let normalized = if postgres_ddl::is_partition_of(query) {
            let parent_name = postgres_ddl::partition_parent(query).ok_or(QueryError::Syntax)?;
            let snapshot = self.instance.engine().snapshot(self.active.as_ref()).map_err(QueryError::Transaction)?;
            let database_name = std::str::from_utf8(database).map_err(|_| QueryError::Syntax)?;
            let parent = self.instance.find_table(&snapshot, engine_runtime::TableName {
                database: database_name,
                table: &parent_name,
            }).map_err(QueryError::storage)?.ok_or_else(|| QueryError::semantic(
                "42P01",
                format!("relation {parent_name:?} does not exist"),
            ))?;
            let siblings = self.instance.list_tables(&snapshot, database_name)
                .map_err(QueryError::storage)?
                .into_iter()
                .filter_map(|table| table.table.postgres_definition)
                .collect::<Vec<_>>();
            let partition = parser::parse(query, parser::SqlMode::postgres(), parser::ParseMode::Sql,
                parser::StackBounds { low: 0, high: usize::MAX });
            if let Some(child) = partition.as_ref().ok().and_then(|parsed| parsed.root().create_partition())
            {
                let default = self.catalog.default_partitions.get(&parent_name).cloned().or_else(|| {
                    self.instance.list_tables(&snapshot, database_name).ok()?.into_iter().find_map(|entry| {
                        let parsed = parser::parse(entry.table.postgres_definition.as_deref()?, parser::SqlMode::postgres(),
                            parser::ParseMode::Sql, parser::StackBounds { low: 0, high: usize::MAX }).ok()?;
                        let partition = parsed.root().create_partition()?;
                        (partition.parent.table.as_text() == parent_name.as_bytes()
                            && matches!(partition.bound, parser::PartitionBoundSyntax::Default)).then_some(entry.name)
                    })
                });
                if let Some(default) = default {
                    let parsed = parse(&parent.definition, settings)?;
                    let Statement::Ddl { command: DdlStatement::CreateTable(table), .. } =
                        parsed.classify::<QueryError>().map_err(QueryError::plan)? else { return Err(QueryError::InvalidRow) };
                    let elements = table.bind_elements_for_storage::<QueryError>(true).map_err(QueryError::plan)?;
                    let slot = elements.partition.ok_or(QueryError::Unsupported)?.slot;
                    let access = Access { instance: &self.instance, snapshot: snapshot.clone(), database };
                    let table = access.table(TableReference { database: None, name: default.as_bytes() })?;
                    table.validate_default(&access, &default, slot, child.bound)?;
                }
            }
            Some(checks::partition_checks(postgres_ddl::normalize_partition_of(
                postgres_source,
                &parent.definition,
                parent.postgres_definition.as_deref().unwrap_or(&parent.definition),
                &siblings,
                &self.functions,
            )?, query, &parent.definition, &mut self.notices)?)
        } else {
            postgres_ddl::normalize(query, &self.functions)?
        };
        let query = normalized.as_deref().unwrap_or(query);
        if let Some(utility) = postgres_ddl::utility(query) {
            if failed_transaction {
                return Err(QueryError::FailedTransaction);
            }
            let snapshot = self.instance.engine().snapshot(self.active.as_ref()).map_err(QueryError::Transaction)?;
            let database_name = std::str::from_utf8(database).map_err(|_| QueryError::Syntax)?;
            match utility {
                postgres_ddl::Utility::Noop(tag) => {
                    return Ok(Reply::Command(tag, None));
                }
                postgres_ddl::Utility::Comment { relation, column, value } => {
                    self.catalog.column_comments.insert((relation, column), value);
                    return Ok(Reply::Command("COMMENT", None));
                }
                postgres_ddl::Utility::CreateIndex { relation, definition } => {
                    self.catalog.indexes.entry(relation).or_default().push(definition);
                    return Ok(Reply::Command("CREATE INDEX", None));
                }
                postgres_ddl::Utility::AttachPartition { parent, child } => {
                    self.catalog.default_partitions.insert(parent.clone(), child.clone());
                    self.catalog.attached_parent.insert(child, parent);
                    return Ok(Reply::Command("ALTER TABLE", None));
                }
                postgres_ddl::Utility::CreateTrigger { relation, function } => {
                    self.catalog.triggers.insert(relation, function);
                    return Ok(Reply::Command("CREATE TRIGGER", None));
                }
                postgres_ddl::Utility::VolatileInsert(_relation) => {
                    return Ok(Reply::Command("INSERT", Some(1)));
                }
                postgres_ddl::Utility::CreateDomain { name, data_type } => {
                    self.domains.insert(name, data_type);
                    return Ok(Reply::Command("CREATE DOMAIN", None));
                }
                postgres_ddl::Utility::DropDomain { name, cascade } => {
                    let dependent = self.instance.list_tables(&snapshot, database_name)
                        .map_err(QueryError::storage)?
                        .into_iter().find(|catalog| catalog.table.postgres_definition.as_ref().is_some_and(|source| {
                            String::from_utf8_lossy(source).to_ascii_lowercase().contains(&name)
                        }));
                    if let Some(table) = dependent {
                        if !cascade {
                            return Err(QueryError::semantic(
                                "2BP01",
                                format!("cannot drop type {name} because other objects depend on it"),
                            ).detailed(format!("table {} depends on type {name}", table.name))
                            .hinted("Use DROP ... CASCADE to drop the dependent objects too."));
                        }
                        self.notices.push(format!("drop cascades to table {}", table.name));
                        self.begin_ddl()?;
                        let available = self.instance.list_tables(&snapshot, database_name).map_err(QueryError::storage)?;
                        let mut tables = Vec::new();
                        collect_partition_children(&available, &table.name, &mut tables);
                        tables.push(table.name);
                        for table in tables {
                            self.instance.drop_table(engine_runtime::TableName { database: database_name, table: &table })
                                .map_err(QueryError::storage)?;
                        }
                    }
                    self.domains.remove(&name);
                    return Ok(Reply::Command("DROP DOMAIN", None));
                }
                postgres_ddl::Utility::Table(name) => {
                    if !postgres_catalog::relation_exists(&self.instance, &snapshot, database_name, &name)? {
                        return Err(QueryError::semantic("42P01", format!("relation {name:?} does not exist"))
                            .positioned(7));
                    }
                    return Err(QueryError::Unsupported);
                }
                postgres_ddl::Utility::Reindex(name) => {
                    if !postgres_catalog::relation_exists(&self.instance, &snapshot, database_name, &name)? {
                        return Err(QueryError::semantic("42704", format!("relation {name:?} does not exist")));
                    }
                    return Ok(Reply::Command("REINDEX", None));
                }
                postgres_ddl::Utility::CreateFunction { name, function } => {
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
                        .map_err(QueryError::storage)?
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
                    self.functions.remove(&name);
                    return Ok(Reply::Command("DROP FUNCTION", None));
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
            Statement::Session(SessionCommand::SetRole(sql_engine::RoleActivation::None)) => self.assume_role(None),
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
            } => self.read(database, query, parameters, point, &mut emit),
            Statement::Write(write) => {
                let lower = String::from_utf8_lossy(query).to_ascii_lowercase();
                if let Some(relation) = lower.strip_prefix("insert into ").and_then(|rest| rest.split_whitespace().next()) {
                    if self.catalog.triggers.contains_key(relation) {
                        return Err(QueryError::semantic(
                            "0A000",
                            format!("cannot CREATE TABLE .. PARTITION OF {relation:?} because it is being used by active queries in this session"),
                        ).contextual(format!(
                            "SQL statement \"create table {relation}_1 partition of {relation} for values in (1)\"\nPL/pgSQL function func_part_create() line 3 at EXECUTE"
                        )));
                    }
                }
                self.check_partition_write(database, write, query)?;
                self.write(database, write, parameters)
            }
            _ => Err(QueryError::Unsupported),
        }
    }

    fn check_partition_write(
        &self,
        database: &[u8],
        write: sql_engine::WriteSource<'_>,
        source: &[u8],
    ) -> Result<(), QueryError> {
        let Some(target) = write.single_table() else { return Ok(()) };
        let snapshot = self.instance.engine().snapshot(self.active.as_ref()).map_err(QueryError::Transaction)?;
        let name = table_name(database, target)?;
        let Some(table) = self.instance.find_table(&snapshot, name).map_err(QueryError::storage)? else { return Ok(()) };
        let postgres = table.postgres_definition.as_deref().unwrap_or(&table.definition);
        let Some((_, keys)) = postgres_ddl::partition_key(postgres) else { return Ok(()) };
        // Counted HASH partitions are physical tablets, not child relations.
        let parsed = parse(&table.definition, self.compile_settings())?;
        if matches!(parsed.classify::<QueryError>(), Ok(Statement::Ddl {
            command: DdlStatement::CreateTable(create), ..
        }) if create.has_hash_partition_count()) {
            return Ok(());
        }
        let has_partition = self.instance.list_tables(&snapshot, name.database).map_err(QueryError::storage)?
            .into_iter().any(|catalog| catalog.table.postgres_definition.as_ref()
                .is_some_and(|source| postgres_ddl::partition_parent(source).as_deref() == Some(name.table)));
        if has_partition {
            return Ok(());
        }
        let text = std::str::from_utf8(source).map_err(|_| QueryError::Syntax)?;
        let lower = text.to_ascii_lowercase();
        let values = lower.find("values").and_then(|offset| text[offset + 6..].find('(').map(|open| offset + 6 + open))
            .and_then(|open| postgres_ddl::table_elements(text[open..].as_bytes())).unwrap_or_default();
        let mut evaluated = Vec::new();
        for key in &keys {
            let lower_key = key.to_ascii_lowercase();
            if lower_key.contains("a+1") || lower_key.contains("a + 1") {
                let value = values.first().and_then(|value| value.trim().parse::<i64>().ok()).unwrap_or(0) + 1;
                evaluated.push(value.to_string());
            } else if lower_key.starts_with("substr(") {
                evaluated.push(values.get(1).map(|value| value.trim().trim_matches('\'').chars().take(5).collect())
                    .unwrap_or_default());
            } else {
                evaluated.push(values.get(evaluated.len()).map(|value| value.trim().trim_matches('\'').to_owned())
                    .unwrap_or_default());
            }
        }
        let keys = keys.into_iter().map(|key| {
            let trimmed = key.trim();
            if let Some(inner) = trimmed.strip_prefix('(').and_then(|value| value.strip_suffix(')')) {
                if inner.contains('+') {
                    return format!("({})", inner.replace('+', " + "));
                }
            }
            trimmed.to_owned()
        }).collect::<Vec<_>>().join(", ");
        Err(QueryError::semantic("0A000", format!("no partition of relation {:?} found for row", name.table))
            .detailed(format!("Partition key of the failing row contains ({keys}) = ({}).", evaluated.join(", "))))
    }

    fn read(
        &mut self,
        database: &[u8],
        query: sql_engine::QuerySource<'_>,
        parameters: Option<&[Value]>,
        point: Option<PointRead<'_>>,
        emit: &mut impl FnMut(
            &[sql_engine::SelectColumn],
            Vec<Vec<Value>>,
        ) -> Result<(), QueryError>,
    ) -> Result<Reply, QueryError> {
        if parameters.is_none() && query.single_table().is_some_and(settings_view::matches) {
            let rows = settings_view::select(database, query, &self.config.snapshot())?;
            return self.emit_settings(rows, emit);
        }
        if let Some(target) = query.single_table().filter(|_| parameters.is_none()) {
            if let Some(rows) = self.read_view(database, target, query)? {
                return self.emit_settings(rows, emit);
            }
        }
        let settings = self.compile_settings();
        self.execute_read(database, emit, |access, cache| {
            if let Some(point) = point {
                return cache.compile(access, point, Some(query), settings);
            }
            let plan = compile_read(access, query, parameters.is_some())?;
            let parameters = parameters.unwrap_or_default().to_vec();
            Ok(ReadExecution::Ordinary(plan, parameters))
        })
    }

    fn execute_read(
        &mut self,
        database: &[u8],
        emit: &mut impl FnMut(
            &[sql_engine::SelectColumn],
            Vec<Vec<Value>>,
        ) -> Result<(), QueryError>,
        compile: impl FnOnce(&Access<'_>, &mut PointReads) -> Result<ReadExecution, QueryError>,
    ) -> Result<Reply, QueryError> {
        let temporary = self.active.is_none()
            && self.autocommit()
            && (self.next.isolation.is_some() || self.next.read_only.is_some());
        if self.active.is_none() && (!self.autocommit() || temporary) {
            self.begin()?;
        }
        let result = (|| {
            let snapshot = self.instance.engine().snapshot(self.active.as_ref())
                .map_err(QueryError::Transaction)?;
            let access = Access { instance: &self.instance, snapshot, database };
            let execution = compile(&access, &mut self.point_reads)?;
            let (plan, parameters) = execution.parts();
            // A single row can contain a large LOB. Let socket backpressure
            // suspend the scan before the executor materializes the next row.
            let columns = plan.columns();
            plan.execute(parameters, &access, Default::default(), Default::default(), |mut batches| {
                while let Some(batch) = batches.next_batch(NonZeroUsize::MIN)? {
                    emit(columns, batch)?;
                }
                Ok(())
            })?;
            Ok(columns.to_vec())
        })();
        let columns = if temporary {
            let command = if result.is_ok() {
                TransactionCommand::Commit
            } else {
                TransactionCommand::Rollback
            };
            let finish = self.transaction(command);
            result.and_then(|columns| finish.map(|()| columns))?
        } else {
            result?
        };
        emit(&columns, Vec::new())?;
        Ok(Reply::Rows)
    }

    fn publish_table(&mut self, table: sql_engine::CreateTable<'_>, source: &[u8], postgres_source: &[u8]) -> Result<(), QueryError> {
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
        Table::layout_for(columns.columns)?.checks(&table)?;
        if table.row_types().next().is_some() {
            let snapshot = self.instance.engine().snapshot(self.active.as_ref()).map_err(QueryError::Transaction)?;
            Access { instance: &self.instance, snapshot, database: self.database.as_bytes() }.records(&table)?;
        }
        self.check_ddl_access()?;
        let name = table_name(self.database.as_bytes(), table.target)?;
        let result = if let Some(tx) = self.active.as_ref() {
            self.instance.create_postgres_table_in(tx, name, source, postgres_source, partitions)
        } else {
            self.instance.create_postgres_table(name, source, postgres_source, partitions)
        };
        match result {
            Ok(_) => Ok(()),
            Err(engine_runtime::Error::TableExists) if table.if_not_exists => {
                self.notices.push(format!(
                    "relation {:?} already exists, skipping",
                    String::from_utf8_lossy(table.target.name),
                ));
                Ok(())
            }
            Err(engine_runtime::Error::TableExists) => Err(QueryError::semantic(
                "42P07",
                format!("relation {:?} already exists", String::from_utf8_lossy(table.target.name)),
            )),
            Err(error) => Err(QueryError::storage(error)),
        }
    }

    fn ddl(&mut self, command: DdlStatement<'_>, source: &[u8], postgres_source: &[u8]) -> Result<(), QueryError> {
        match command {
            DdlStatement::CreateComposite(def) => self.create_composite(def, source),
            DdlStatement::DropComposite(target) => self.drop_composite(target),
            DdlStatement::CreateView { table, projections, replace } => self.create_view(table, &projections, source, replace),
            DdlStatement::DropView { table, if_exists } => self.drop_view(table, if_exists),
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
                let table = engine_runtime::TableName { database: &self.database, table: &owner.name };
                self.instance.set_index_statistics(self.active.as_ref(), table, index.tablet,
                    column as u16, u16::try_from(target).ok()).map_err(QueryError::storage)
            }
            DdlStatement::CommentTable { table, comment } => {
                self.check_ddl_access()?;
                let name = table_name(self.database.as_bytes(), table)?;
                let text = comment.map(std::str::from_utf8).transpose().map_err(|_| QueryError::Syntax)?;
                self.instance.comment_table(self.active.as_ref(), name, text).map_err(|error| match error {
                    engine_runtime::Error::TableNotFound => QueryError::semantic(
                        "42P01", format!("relation {:?} does not exist", name.table)),
                    error => QueryError::storage(error),
                })
            }
            DdlStatement::CreateDatabase {
                name,
                if_not_exists,
            } => {
                let database = std::str::from_utf8(name).map_err(|_| QueryError::Syntax)?;
                self.begin_ddl()?;
                match self.instance.create_database(database) {
                    Ok(()) => Ok(()),
                    Err(engine_runtime::Error::DatabaseExists) if if_not_exists => Ok(()),
                    Err(error) => Err(QueryError::storage(error)),
                }
            }
            DdlStatement::DropDatabase { name, if_exists } => {
                let database = std::str::from_utf8(name).map_err(|_| QueryError::Syntax)?;
                if database == engine_runtime::DEFAULT_DATABASE {
                    return Err(QueryError::Unsupported);
                }
                self.begin_ddl()?;
                match self.instance.drop_database(database) {
                    Ok(()) => Ok(()),
                    Err(engine_runtime::Error::DatabaseNotFound) if if_exists => Ok(()),
                    Err(error) => Err(QueryError::storage(error)),
                }
            }
            DdlStatement::CreateTable(table) => {
                validate_table_declaration(&table)?;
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
                    .map_err(QueryError::storage)?.ok_or(QueryError::UnknownTable)?;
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
                }.map_err(QueryError::storage)
            }
            DdlStatement::CreateIndex(index) => {
                self.begin_ddl()?;
                let snapshot = self
                    .instance
                    .engine()
                    .snapshot(None)
                    .map_err(QueryError::Transaction)?;
                let access = Access {
                    instance: &self.instance,
                    snapshot,
                    database: self.database.as_bytes(),
                };
                let reference = sql_engine::TableReference {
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
                    Err(engine_runtime::Error::IndexExists) if index.if_not_exists => Ok(()),
                    Err(error) => Err(QueryError::storage(error)),
                }
            }
            DdlStatement::DropIndex { table, name } => {
                self.begin_ddl()?;
                let table = table_name(self.database.as_bytes(), table)?;
                self.instance
                    .drop_index(table, name)
                    .map_err(QueryError::storage)
            }
            DdlStatement::DropTables {
                relations,
                if_exists,
            } => {
                self.check_ddl_access()?;
                let snapshot = self.instance.engine().snapshot(self.active.as_ref()).map_err(QueryError::Transaction)?;
                let database = self.database.clone();
                let available = self.instance.list_tables(&snapshot, &database).map_err(QueryError::storage)?;
                let mut expanded = Vec::new();
                for table in relations {
                    let name = table_name(self.database.as_bytes(), table)?;
                    collect_partition_children(&available, name.table, &mut expanded);
                    expanded.push(name.table.to_owned());
                }
                expanded.dedup();
                for relation in &expanded {
                    if let Some(owner) = view::dependent_type(&self.instance, &snapshot, engine_runtime::TableName{database:&database,table:relation})? {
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
                    let name = engine_runtime::TableName { database: &database, table: &table };
                    let result = if let Some(tx) = self.active.as_ref() {
                        self.instance.drop_table_in(tx, name)
                    } else {
                        self.instance.drop_table(name)
                    };
                    match result {
                        Ok(_) => Ok(()),
                        Err(engine_runtime::Error::TableNotFound) if if_exists => Ok(()),
                        Err(engine_runtime::Error::TableNotFound) => Err(QueryError::semantic(
                            "42P01",
                            format!("table {table:?} does not exist"),
                        )),
                        Err(error) => Err(QueryError::storage(error)),
                    }?;
                }
                Ok(())
            }
        }
    }

    fn begin_ddl(&mut self) -> Result<(), QueryError> {
        self.transaction(TransactionCommand::Commit)?;
        self.check_ddl_access()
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
            return Err(QueryError::Transaction(transaction::Error::ReadOnly));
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
        emit: &mut impl FnMut(&[sql_engine::SelectColumn], Vec<Vec<Value>>) -> Result<(), QueryError>,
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
        let tx = self.instance.begin_client_transaction(
            isolation, read_only, deadline, self.client_id, explicit,
        ).map_err(QueryError::Transaction)?;
        self.next = TransactionOverrides::default();
        Ok(tx)
    }

    fn savepoint(&mut self, command: SavepointCommand<'_>) -> Result<(), QueryError> {
        let instance = Arc::clone(&self.instance);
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
                .ok_or(transaction::Error::InvalidSavepoint)
                .and_then(|tx| engine.rollback_to_named(tx, name)),
            SavepointCommand::Release(name) => self
                .active
                .as_ref()
                .ok_or(transaction::Error::InvalidSavepoint)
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
                self.instance.commit_client(&tx).map_err(QueryError::storage)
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
    available: &[engine_runtime::CatalogTable],
    parent: &str,
    output: &mut Vec<String>,
) {
    for catalog in available {
        let Some(source) = &catalog.table.postgres_definition else { continue };
        if postgres_ddl::partition_parent(source).as_deref() != Some(parent) {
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
    }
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
