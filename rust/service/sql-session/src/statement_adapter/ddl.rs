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

//! Bind native table definitions before passing a physical schema to the catalog.

use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use sql_engine::{CreateTable, DdlStatement, InlineIndex};
use catalog_metadata::change::{DatabaseDefinition, ObjectId, RelationDefinition};
use catalog_metadata::column_history::{ColumnDefinition, ColumnKind};
use catalog::{CatalogEdit, CatalogWriter, reserve_tablets};

use crate::native_bridge::ffi::{
    NativeColumnType, NativeCreateColumn, NativeCreateTable, NativeRowLayout,
    allocate_native_object_id, allocate_native_schema_revision, create_native_tablet, lock_native_index_base,
    physical_schema_version, refresh_physical_catalog, remove_native_tablets,
};
use crate::native_catalog::{
    Access, Catalog, CatalogError, LOCAL_TENANT_ID, NativeIndexFact, Session, Table, adapt_column, name_matches, storage_column,
};
use crate::native_connection::{Diagnostic, QUERY_INTERRUPTED, signaled};
use super::StatementError;
use crate::native_transaction::backfill_native_index;

const RETRY_LATER: i32 = -4023; // OB_EAGAIN
const RETRY_SCHEMA: i32 = -5627; // OB_SCHEMA_EAGAIN
fn check_storage(code: i32) -> table_access::Result<()> {
    if code == 0 { Ok(()) } else { Err(table_access::Error::Engine(code)) }
}

pub(crate) enum Plan<'sql> {
    Relation(CreatePlan),
    Drop { names: Vec<DropTarget>, sql: &'sql [u8], if_exists: bool },
    DropIndex { table: sql_engine::TableReference<'sql>, name: &'sql [u8], sql: &'sql [u8] },
    Database { name: Vec<u8>, sql: &'sql [u8], if_not_exists: bool },
}

impl Plan<'_> {
    pub(crate) fn execute(&self, session: &Session, timeout_us: i64, closed: Option<&AtomicBool>,
        diagnostics: &mut Vec<Diagnostic>,
    ) -> i32 {
        match self {
            Self::Relation(plan) => publish_native_table(session, plan, timeout_us, closed),
            Self::Drop { names, sql, if_exists } =>
                publish_drop(session, names, sql, *if_exists, timeout_us, closed, diagnostics),
            Self::DropIndex { table, name, sql } =>
                publish_drop_index(session, *table, name, sql, timeout_us, closed),
            Self::Database { name, sql, if_not_exists } => publish_database(session, name, sql, *if_not_exists, timeout_us, closed),
        }
    }
}

pub(crate) fn bind<'sql>(
    session: &Session, ddl: DdlStatement<'sql>, sql: &'sql [u8],
) -> Result<Option<Plan<'sql>>, StatementError> {
    match ddl {
        DdlStatement::CreateTable(ddl) => bind_create(session, ddl, sql).map(|plan| plan.map(Plan::Relation)),
        DdlStatement::DropTables { relations, if_exists } => {
            let names: Vec<_> = relations.into_iter().map(|name| DropTarget {
                database: name.database.map(<[u8]>::to_vec),
                table: name.name.to_vec(),
            }).collect();
            resolve_drop_targets(&mut session.catalog()?, &names, if_exists)?;
            Ok(Some(Plan::Drop { names, sql, if_exists }))
        }
        DdlStatement::CreateIndex(index) => bind_create_index(session, index, sql).map(|plan| plan.map(Plan::Relation)),
        DdlStatement::DropIndex { table, name } => {
            resolve_drop_index(&mut session.catalog()?, table, name)?;
            Ok(Some(Plan::DropIndex { table, name, sql }))
        }
        DdlStatement::CreateDatabase { name, if_not_exists } => {
            let (name, exists) = session.catalog()?.create_database_target(name)?;
            if exists {
                return if if_not_exists { Ok(None) } else { Err(CatalogError::Engine(-5158).into()) };
            }
            Ok(Some(Plan::Database { name, sql, if_not_exists }))
        }
    }
}

fn resolve_drop_index(
    catalog: &mut Catalog<'_>, table: sql_engine::TableReference<'_>, name: &[u8],
) -> Result<(Table, NativeIndexFact), CatalogError> {
    let table = catalog.resolve(table.database, table.name, Access::Index)?;
    catalog.require_base_storage(&table, true)?;
    let index = catalog.indexes(&table)?.into_iter().find(|index| name_matches(false, &index.name, name))
        .ok_or(CatalogError::Engine(-5209))?;
    if !index.ordinary_local || !index.available || index.partitioned || index.tablet_id == 0 {
        return Err(CatalogError::UnsupportedTable);
    }
    Ok((table, index))
}

fn publish_drop_index(
    session: &Session, table: sql_engine::TableReference<'_>, name: &[u8], sql: &[u8],
    timeout_us: i64, closed: Option<&AtomicBool>,
) -> i32 {
    let publish = || -> table_access::Result<()> {
        let (expires, deadline) = publication_deadlines(timeout_us)?;
        let cancelled = || check_connected(closed);
        let mut writer = CatalogWriter::acquire(expires, cancelled)?;
        let mut catalog = session.catalog().map_err(publication_error)?;
        let (table, index) = resolve_drop_index(&mut catalog, table, name).map_err(publication_error)?;
        let published = writer.publish(deadline, allocate_revision, |catalog| {
            check_storage(lock_native_index_base(
                table_access::point_adapter::statement(catalog.statement()), table.id(),
            ))?;
            catalog.require_table(ObjectId(table.id()), table.version())?;
            let tablet = catalog.drop_index(ObjectId(table.id()), ObjectId(index.id), index.version, sql)?;
            check_storage(remove_native_tablets(
                table_access::point_adapter::statement(catalog.statement()), &[tablet],
            ))
        }, cancelled)?;
        refresh_committed(published, deadline)
    };
    publish().err().map_or(0, table_access::Error::code)
}

pub(crate) struct DropTarget {
    database: Option<Vec<u8>>,
    table: Vec<u8>,
}

fn resolve_drop_targets(
    catalog: &mut Catalog<'_>, names: &[DropTarget], if_exists: bool,
) -> Result<(Vec<Table>, Vec<Diagnostic>), CatalogError> {
    let mut tables = Vec::<Table>::new();
    let mut notes = Vec::new();
    for target in names {
        match catalog.resolve(target.database.as_deref(), &target.table, Access::Drop) {
            Ok(table) if tables.iter().any(|other| other.id() == table.id()) => (),
            Ok(table) => tables.push(table),
            Err(CatalogError::UnknownTable) => {
                let database = catalog.authorize_drop(target.database.as_deref(), &target.table)?;
                if !if_exists {
                    return Err(CatalogError::Engine(-5201));
                }
                let mut message = b"Unknown table '".to_vec();
                message.extend_from_slice(&database);
                message.push(b'.');
                message.extend_from_slice(&target.table);
                message.push(b'\'');
                notes.push(Diagnostic { level: b"Note", code: 1051, message });
            }
            Err(error) => return Err(error),
        }
    }
    Ok((tables, notes))
}

fn publish_drop(
    session: &Session, names: &[DropTarget], sql: &[u8], if_exists: bool,
    timeout_us: i64, closed: Option<&AtomicBool>, diagnostics: &mut Vec<Diagnostic>,
) -> i32 {
    use catalog_metadata::revision::StoredValue;
    use table_access::{catalog::committed_schema_version, read_transaction, Error};

    let publish = || -> table_access::Result<Vec<Diagnostic>> {
        let (expires, deadline) = publication_deadlines(timeout_us)?;
        let cancelled = || check_connected(closed);
        let mut writer = CatalogWriter::acquire(expires, cancelled)?;
        let mut catalog = session.catalog().map_err(publication_error)?;
        let (mut tables, notes) = resolve_drop_targets(&mut catalog, names, if_exists)
            .map_err(|error| match error {
                CatalogError::AccessDenied => Error::Engine(-5171),
                CatalogError::NoDatabase => Error::Engine(-5134),
                CatalogError::UnknownDatabase => Error::Engine(-5154),
                CatalogError::UnsupportedTable => Error::Unsupported,
                other => publication_error(other),
            })?;
        if tables.is_empty() {
            return Ok(notes);
        }
        let recycle_disabled = read_transaction(|statement| {
            let version = committed_schema_version(statement)?;
            let value = crate::native_session_variables::system_variable_at(
                statement, version, b"recyclebin", |value| Some(value.to_vec()),
            )?;
            Ok(matches!(value, Some(StoredValue::Value(value)) if value == b"0" || value.eq_ignore_ascii_case(b"off")))
        })?;
        if !recycle_disabled {
            return Err(Error::Unsupported);
        }
        tables.sort_by_key(|table| table.id());
        let published = writer.publish(deadline, allocate_revision, |catalog| {
            for table in &tables {
                check_storage(lock_native_index_base(
                    table_access::point_adapter::statement(catalog.statement()), table.id(),
                ))?;
            }
            let mut tablets = Vec::new();
            for table in &tables {
                tablets.extend(catalog.drop_table(ObjectId(table.id()), table.version(), sql)?);
            }
            check_storage(remove_native_tablets(
                table_access::point_adapter::statement(catalog.statement()), &tablets,
            ))
        }, cancelled)?;
        refresh_committed(published, deadline)?;
        Ok(notes)
    };
    match publish() {
        Ok(notes) => {
            diagnostics.extend(notes);
            0
        }
        Err(error) => error.code(),
    }
}

pub(crate) struct CreatePlan {
    tenant_id: u64,
    case_mode: i32,
    catalog_version: i64,
    database_version: i64,
    database: Vec<u8>,
    definition: RelationDefinition,
    index_base: Option<IndexBase>,
    inline_indexes: Vec<InlineIndex>,
}

struct IndexBase {
    id: ObjectId,
    version: i64,
    tablet: u64,
    key_slot: usize,
    layout: NativeRowLayout,
}

fn bind_create(session: &Session, ddl: CreateTable<'_>, sql: &[u8]) -> Result<Option<CreatePlan>, StatementError> {
    let mut catalog = session.catalog()?;
    let (database, table, occupied) = catalog.create_target(ddl.target.database, ddl.target.name)?;
    let (tenant_id, user_id, case_mode) = catalog.ddl_identity();
    let elements = ddl.bind_elements()?;
    if occupied {
        return if ddl.if_not_exists { Ok(None) } else { Err(CatalogError::Engine(-5020).into()) };
    }
    Ok(Some(CreatePlan {
        tenant_id, case_mode, catalog_version: catalog.version(),
        database_version: database.version, database: database.name,
        definition: RelationDefinition {
            database_id: database.id, user_id, name: table, source_sql: sql.to_vec(),
            base: None, columns: elements.columns,
        },
        index_base: None, inline_indexes: elements.indexes,
    }))
}

fn bind_create_index(
    session: &Session, index: sql_engine::CreateIndex<'_>, sql: &[u8],
) -> Result<Option<CreatePlan>, StatementError> {
    let key_name = &index.column;
    let mut catalog = session.catalog()?;
    let base = catalog.resolve(index.database, index.table, Access::Index)?;
    let tablet = catalog.require_base_storage(&base, true)?;
    let name = index.name;
    if name.is_empty() || name.len() > 64 || name.contains(&0) {
        return Err(CatalogError::InvalidIdentifier.into());
    }
    if catalog.indexes(&base)?.iter().any(|index| name_matches(false, &index.name, name)) {
        return if index.if_not_exists { Ok(None) } else { Err(CatalogError::Engine(-5025).into()) };
    }
    let mut columns = catalog.column_definitions(&base)?;
    columns.sort_by_key(|column| (column.key_position == 0, column.key_position, column.id));
    let Some(primary) = columns.first().filter(|column| column.key_position == 1) else {
        return Err(StatementError::Unsupported);
    };
    if !matches!(primary.data_type, ColumnKind::Signed(_))
        || columns[1..].iter().any(|column| column.key_position != 0)
        || columns.iter().any(|column| !column.visible || column.generated
            || column.data_type == ColumnKind::Other || column.storage.descending)
    {
        return Err(StatementError::Unsupported);
    }
    let slot = columns.iter().position(|column| name_matches(false, &column.name, key_name))
        .ok_or(StatementError::UnknownColumn)?;
    if slot == 0 || !columns[slot].data_type.supports_native_index_key() {
        return Err(StatementError::Unsupported);
    }
    let index_columns = vec![index_column(&columns[slot], 1), index_column(primary, 2)];
    let layout = NativeRowLayout {
        columns: columns.into_iter().map(|column| storage_column(&adapt_column(column))).collect(),
        key_columns: 1,
    };
    let (tenant_id, user_id, case_mode) = catalog.ddl_identity();
    Ok(Some(CreatePlan {
        tenant_id, case_mode, catalog_version: catalog.version(),
        database_version: base.database_version(), database: base.names().0.to_vec(),
        definition: RelationDefinition {
            database_id: base.database_id(), user_id, name: name.to_vec(), source_sql: sql.to_vec(),
            base: Some(ObjectId(base.id())), columns: index_columns,
        },
        index_base: Some(IndexBase {
            id: ObjectId(base.id()), version: base.version(), tablet, key_slot: slot, layout,
        }),
        inline_indexes: Vec::new(),
    }))
}

fn publication_deadlines(timeout_us: i64) -> table_access::Result<(Instant, i64)> {
    let expires = Instant::now() + Duration::from_micros(timeout_us.max(0) as u64);
    let deadline = SystemTime::now().duration_since(UNIX_EPOCH).ok()
        .and_then(|now| i64::try_from(now.as_micros()).ok())
        .and_then(|now| now.checked_add(timeout_us))
        .ok_or(table_access::Error::Unexpected)?;
    Ok((expires, deadline))
}

fn check_connected(closed: Option<&AtomicBool>) -> table_access::Result<()> {
    if signaled(closed) {
        Err(table_access::Error::Engine(QUERY_INTERRUPTED))
    } else {
        Ok(())
    }
}

fn publication_error(error: CatalogError) -> table_access::Error {
    match error {
        CatalogError::Engine(code) => table_access::Error::Engine(code),
        _ => table_access::Error::Engine(RETRY_SCHEMA),
    }
}

fn next_object_id(deadline: i64) -> table_access::Result<ObjectId> {
    let mut id = 0;
    check_storage(allocate_native_object_id(deadline, &mut id))?;
    Ok(ObjectId(id))
}

fn allocate_revision() -> table_access::Result<i64> {
    let mut revision = 0;
    check_storage(allocate_native_schema_revision(&mut revision))?;
    Ok(revision)
}

fn refresh_committed(published: i64, deadline: i64) -> table_access::Result<()> {
    loop {
        match refresh_physical_catalog(published, deadline) {
            RETRY_LATER | RETRY_SCHEMA => std::thread::sleep(Duration::from_millis(5)),
            0 => return Ok(()),
            code => return Err(table_access::Error::Engine(code)),
        }
    }
}

fn publish_database(session: &Session, name: &[u8], sql: &[u8], if_not_exists: bool,
    timeout_us: i64, closed: Option<&AtomicBool>,
) -> i32 {
    let publish = || -> table_access::Result<()> {
        let (expires, deadline) = publication_deadlines(timeout_us)?;
        let cancelled = || check_connected(closed);
        let mut writer = CatalogWriter::acquire(expires, cancelled)?;
        let mut catalog = session.catalog().map_err(publication_error)?;
        let (name, exists) = catalog.create_database_target(name).map_err(publication_error)?;
        if exists {
            return if if_not_exists { Ok(()) } else { Err(catalog::DATABASE_EXISTS) };
        }
        let case_sensitive = catalog.ddl_identity().2 == 0;
        let published = writer.publish(deadline, allocate_revision, |catalog| {
            catalog.create_database(next_object_id(deadline)?,
                &DatabaseDefinition { name: &name, source_sql: sql }, case_sensitive)
        }, cancelled)?;
        refresh_committed(published, deadline)
    };
    publish().err().map_or(0, table_access::Error::code)
}

fn publish_native_table(
    session: &Session, plan: &CreatePlan, timeout_us: i64, closed: Option<&AtomicBool>,
) -> i32 {
    let publish = || -> table_access::Result<()> {
        let (expires, deadline) = publication_deadlines(timeout_us)?;
        let cancelled = || check_connected(closed);
        let mut writer = CatalogWriter::acquire(expires, cancelled)?;
        if plan.tenant_id != LOCAL_TENANT_ID {
            return Err(table_access::Error::Engine(RETRY_SCHEMA));
        }
        let mut catalog = session.catalog().map_err(publication_error)?;
        if let Some(base) = &plan.index_base {
            catalog.authorize_index_create(plan.definition.database_id, base.id.0).map_err(publication_error)?;
        } else {
            catalog.create_target(Some(&plan.database), &plan.definition.name).map_err(publication_error)?;
        }
        let current = catalog.version();
        let mut cached_version = 0;
        check_storage(physical_schema_version(&mut cached_version))?;
        if current != cached_version {
            return Err(table_access::Error::Engine(RETRY_SCHEMA));
        }
        let barrier = if let Some(base) = &plan.index_base {
            let mut barrier = transactions::WriteTransaction::begin(deadline)?;
            let mut statement = barrier.savepoint_statement()?;
            let ret = check_storage(lock_native_index_base(
                table_access::point_adapter::statement(&mut statement), base.id.0,
            ));
            let finished = statement.finish(ret.is_ok());
            ret?;
            finished?;
            Some(barrier)
        } else {
            None
        };
        let result = persist_native_table(&mut writer, plan, deadline, current, cancelled)
            .and_then(|published| refresh_committed(published, deadline));
        if let Some(barrier) = barrier {
            let released = barrier.rollback();
            result?;
            released?;
            return Ok(());
        }
        result
    };
    publish().err().map_or(0, table_access::Error::code)
}

fn persist_native_table(
    writer: &mut CatalogWriter, plan: &CreatePlan, deadline: i64, current: i64,
    before_commit: impl FnOnce() -> table_access::Result<()>,
) -> table_access::Result<i64> {
    let mut tablets = reserve_tablets(1 + plan.inline_indexes.len(), deadline)?.into_iter();
    writer.publish(deadline, allocate_revision, |catalog| {
        catalog.require_database(plan.definition.database_id, plan.database_version)?;
        if let Some(base) = &plan.index_base {
            catalog.require_table(base.id, base.version)?;
        }
        let tablet = tablets.next().ok_or(table_access::Error::Unexpected)?;
        let table = create_relation(catalog, plan, &plan.definition, tablet, None, current, deadline)?;
        for index in &plan.inline_indexes {
            let primary = plan.definition.columns.iter().find(|column| column.key_position == 1)
                .ok_or(table_access::Error::InvalidData)?;
            let columns = vec![index_column(&plan.definition.columns[index.slot], 1), index_column(primary, 2)];
            let definition = RelationDefinition {
                database_id: plan.definition.database_id, user_id: plan.definition.user_id,
                name: index.name.clone(), source_sql: Vec::new(), base: Some(table), columns,
            };
            create_relation(catalog, plan, &definition, tablets.next().ok_or(table_access::Error::Unexpected)?,
                Some(tablet), current, deadline)?;
        }
        Ok(())
    }, before_commit)
}

fn index_column(column: &ColumnDefinition, position: i64) -> ColumnDefinition {
    ColumnDefinition::for_create(column.id, column.name.clone(), column.data_type,
        column.size, position, column.nullable)
}

fn create_relation(
    catalog: &mut CatalogEdit<'_, '_>,
    plan: &CreatePlan,
    definition: &RelationDefinition,
    tablet: u64,
    inline_base_tablet: Option<u64>,
    current: i64,
    deadline: i64,
) -> table_access::Result<ObjectId> {
    let id = next_object_id(deadline)?;
    let relation = catalog.create_relation(id, tablet, definition, plan.case_mode == 0)?;
    let request = storage_request(plan, definition, inline_base_tablet)?;
    check_storage(create_native_tablet(table_access::point_adapter::statement(catalog.statement()),
        &request, &relation.catalog_name(), id.0, tablet, relation.revision))?;
    if plan.index_base.is_some() {
        backfill_native_index(catalog.statement(), &request, current, id.0, tablet, relation.revision)?;
    }
    Ok(id)
}

fn storage_request(
    plan: &CreatePlan, definition: &RelationDefinition, inline_base_tablet: Option<u64>,
) -> table_access::Result<NativeCreateTable> {
    let columns = definition.columns.iter().map(|column| {
        let kind = match column.data_type {
            ColumnKind::Signed(width) => NativeColumnType::signed_column(width).0,
            ColumnKind::Varbinary => NativeColumnType::Varbinary,
            ColumnKind::Utf8mb4 => NativeColumnType::Utf8mb4GeneralCi,
            ColumnKind::Utf8mb4Char => NativeColumnType::Utf8mb4CharGeneralCi,
            ColumnKind::Timestamp => NativeColumnType::Timestamp,
            ColumnKind::MysqlDateTime => NativeColumnType::MysqlDateTime,
            ColumnKind::Other => return Err(table_access::Error::InvalidArgument),
        };
        Ok(NativeCreateColumn {
            id: column.storage.id, name: column.name.clone(), kind,
            size: column.size, key: column.key_position != 0, nullable: column.nullable,
            precision: column.storage.precision, scale: column.storage.scale,
        })
    }).collect::<table_access::Result<Vec<_>>>()?;
    let (base_version, base_tablet, key_slot, layout) = match &plan.index_base {
        Some(base) => (base.version, base.tablet, base.key_slot, base.layout.clone()),
        None => (0, inline_base_tablet.unwrap_or_default(), 0,
            NativeRowLayout { columns: Vec::new(), key_columns: 0 }),
    };
    Ok(NativeCreateTable {
        tenant_id: plan.tenant_id, user_id: plan.definition.user_id, case_mode: plan.case_mode,
        catalog_version: plan.catalog_version, database_id: plan.definition.database_id,
        database_version: plan.database_version, database: plan.database.clone(),
        table: definition.name.to_vec(), sql: definition.source_sql.to_vec(), columns,
        index_base_id: definition.base.map_or(0, |id| id.0), index_base_version: base_version,
        index_base_tablet: base_tablet, index_key_slot: key_slot, index_base_layout: layout,
    })
}
