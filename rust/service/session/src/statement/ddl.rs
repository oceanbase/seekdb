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

use sql_parser::{DatabaseDefinitionSyntax, Node, NodeKind};
use catalog_metadata::change::{BaseRelation, ChangeSet, Column, ColumnKind, DatabaseDefinition, ObjectChange, Precondition, RelationDefinition, FIRST_USER_COLUMN_ID};
use table_access::publication::CatalogWriter;

use crate::native_bridge::ffi::{
    NativeColumnType, NativeCreateColumn, NativeCreateTable, NativeRowLayout,
    allocate_native_schema_revision, create_native_tablet, lock_native_index_base,
    physical_schema_version, refresh_physical_catalog,
};
use crate::native_catalog::{
    Access, CatalogError, LOCAL_TENANT_ID, Session, name_matches, storage_column,
};
use crate::native_connection::{QUERY_INTERRUPTED, disconnected};
use super::QueryError;
use crate::native_transaction::backfill_native_index;

const RETRY_LATER: i32 = -4023; // OB_EAGAIN
const RETRY_SCHEMA: i32 = -5627; // OB_SCHEMA_EAGAIN
fn check_storage(code: i32) -> table_access::Result<()> {
    if code == 0 { Ok(()) } else { Err(table_access::Error::Engine(code)) }
}

pub(crate) enum Plan<'sql> {
    Relation(CreatePlan),
    Database { name: Vec<u8>, sql: &'sql [u8], if_not_exists: bool },
}

impl Plan<'_> {
    pub(crate) fn execute(&self, session: &Session, timeout_us: i64, closed: Option<&AtomicBool>) -> i32 {
        match self {
            Self::Relation(plan) => publish_native_table(session, plan, timeout_us, closed),
            Self::Database { name, sql, if_not_exists } => publish_database(session, name, sql, *if_not_exists, timeout_us, closed),
        }
    }
}

pub(crate) fn bind<'sql>(session: &Session, node: &Node, sql: &'sql [u8]) -> Result<Option<Plan<'sql>>, QueryError> {
    match node.kind() {
        NodeKind::CreateTable => bind_create(session, node, sql).map(|plan| plan.map(Plan::Relation)),
        NodeKind::CreateIndex => bind_create_index(session, node, sql).map(|plan| plan.map(Plan::Relation)),
        NodeKind::CreateDatabase => {
            let Some(DatabaseDefinitionSyntax::Create { name, if_not_exists, options }) = node.database_definition()
                else { return Err(QueryError::Unsupported) };
            if !options.is_empty() {
                return Err(QueryError::Unsupported);
            }
            let (name, exists) = session.catalog()?.create_database_target(name)?;
            if exists {
                return if if_not_exists { Ok(None) } else { Err(CatalogError::Engine(-5158).into()) };
            }
            Ok(Some(Plan::Database { name, sql, if_not_exists }))
        }
        _ => Err(QueryError::Unsupported),
    }
}

pub(crate) struct CreatePlan {
    relation: NativeCreateTable,
    inline_indexes: Vec<InlineIndex>,
}

struct InlineIndex {
    name: Vec<u8>,
    slot: usize,
}

pub(crate) fn bind_create(session: &Session, node: &Node, sql: &[u8]) -> Result<Option<CreatePlan>, QueryError> {
    let ddl = sql_binding::ddl::create_table(node).ok_or(QueryError::Unsupported)?;
    let mut catalog = session.catalog()?;
    let (database, table, occupied) = catalog.create_target(ddl.name.database.map(Node::as_text), ddl.name.table.as_text())?;
    let (tenant_id, user_id, case_mode) = catalog.ddl_identity();
    let (index_elements, column_elements): (Vec<_>, Vec<_>) = ddl.elements.iter()
        .partition(|element| matches!(element.table_index_source(), Some(sql_parser::TableIndexSource::Explicit(_))));
    let columns = sql_binding::ddl::bind_column_elements(column_elements).map_err(|error| match error {
        sql_binding::ddl::ColumnError::Unsupported => QueryError::Unsupported,
        sql_binding::ddl::ColumnError::UnknownColumn => QueryError::UnknownColumn,
    })?.into_iter().enumerate().map(|(slot, column)| NativeCreateColumn {
        id: FIRST_USER_COLUMN_ID + slot as u64,
        name: column.name,
        kind: match column.kind {
            sql_binding::ddl::ColumnKind::Signed(width) => NativeColumnType::signed_column(width).0,
            sql_binding::ddl::ColumnKind::Varbinary => NativeColumnType::Varbinary,
            sql_binding::ddl::ColumnKind::Utf8mb4 => NativeColumnType::Utf8mb4GeneralCi,
        },
        size: column.size,
        key: column.key,
        nullable: column.nullable,
    }).collect::<Vec<_>>();
    let inline_indexes = bind_inline_indexes(&index_elements, &columns)?;
    if occupied {
        return if ddl.if_not_exists { Ok(None) } else { Err(CatalogError::Engine(-5020).into()) };
    }
    Ok(Some(CreatePlan { relation: NativeCreateTable {
        tenant_id, user_id, case_mode, catalog_version: catalog.version(),
        database_id: database.id, database_version: database.version, database: database.name,
        table, sql: sql.to_vec(), columns,
        index_base_id: 0, index_base_version: 0, index_base_tablet: 0, index_key_slot: 0,
        index_base_layout: NativeRowLayout { columns: Vec::new(), key_columns: 0 },
    }, inline_indexes }))
}

fn bind_inline_indexes(elements: &[&Node], columns: &[NativeCreateColumn]) -> Result<Vec<InlineIndex>, QueryError> {
    use sql_parser::{IndexKind, IndexMethod, TableIndexSource};
    let mut indexes = Vec::<InlineIndex>::new();
    for element in elements {
        let Some(TableIndexSource::Explicit(index)) = element.table_index_source() else {
            return Err(QueryError::Unsupported);
        };
        let name = index.name.filter(|name| !name.is_empty() && name.len() <= 64 && !name.contains(&0))
            .ok_or(QueryError::Unsupported)?;
        let mut keys = index.columns();
        let key = keys.next().ok_or(QueryError::Unsupported)?;
        if index.kind != IndexKind::Normal || index.method != IndexMethod::Default
            || index.partition.is_some() || !index.options.is_empty() || keys.len() != 0
            || key.prefix.is_some() || key.explicit_direction {
            return Err(QueryError::Unsupported);
        }
        if indexes.iter().any(|other| name_matches(false, &other.name, name)) {
            return Err(CatalogError::Engine(-5025).into());
        }
        let column = key.plain_name.ok_or(QueryError::Unsupported)?;
        let slot = columns.iter().position(|item| name_matches(false, &item.name, column))
            .ok_or(QueryError::UnknownColumn)?;
        if columns[slot].key {
            return Err(QueryError::Unsupported);
        }
        indexes.push(InlineIndex { name: name.to_vec(), slot });
    }
    Ok(indexes)
}

pub(crate) fn bind_create_index(session: &Session, node: &Node, sql: &[u8]) -> Result<Option<CreatePlan>, QueryError> {
    let index = sql_binding::ddl::create_index(node).ok_or(QueryError::Unsupported)?;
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
    let mut columns = catalog.columns(&base)?;
    columns.sort_by_key(|column| (column.key_position == 0, column.key_position, column.id));
    let Some(primary) = columns.first().filter(|column| column.key_position == 1) else {
        return Err(QueryError::Unsupported);
    };
    if primary.data_type.signed_width().is_none()
        || columns[1..].iter().any(|column| column.key_position != 0)
        || columns.iter().any(|column| !column.visible || column.generated || column.storage.autoincrement
            || column.data_type == NativeColumnType::Other || column.storage.descending)
    {
        return Err(QueryError::Unsupported);
    }
    let slot = columns.iter().position(|column| name_matches(false, &column.name, key_name))
        .ok_or(QueryError::UnknownColumn)?;
    if slot == 0 {
        return Err(QueryError::Unsupported);
    }
    let index_columns = [&columns[slot], primary].into_iter().map(|column| NativeCreateColumn {
        id: column.id as u64, name: column.name.clone(), kind: column.data_type,
        size: column.size, nullable: column.nullable, key: true,
    }).collect();
    let (tenant_id, user_id, case_mode) = catalog.ddl_identity();
    Ok(Some(CreatePlan { relation: NativeCreateTable {
        tenant_id, user_id, case_mode, catalog_version: catalog.version(),
        database_id: base.database_id(), database_version: base.database_version(), database: base.names().0.to_vec(),
        table: name.to_vec(), sql: sql.to_vec(), columns: index_columns,
        index_base_id: base.id(), index_base_version: base.version(), index_base_tablet: tablet,
        index_key_slot: slot, index_base_layout: NativeRowLayout {
            columns: columns.iter().map(storage_column).collect(), key_columns: 1,
        },
    }, inline_indexes: Vec::new() }))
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
    if disconnected(closed) {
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
            return if if_not_exists { Ok(()) } else { Err(table_access::publication::DATABASE_EXISTS) };
        }
        let case_sensitive = catalog.ddl_identity().2 == 0;
        let published = writer.publish(
            deadline,
            &ChangeSet {
                case_sensitive,
                preconditions: &[],
                objects: &[ObjectChange::CreateDatabase(DatabaseDefinition { name: &name, source_sql: sql })],
            },
            allocate_revision,
            |_, _| Ok(()),
            cancelled,
        )?;
        refresh_committed(published, deadline)
    };
    publish().err().map_or(0, table_access::Error::code)
}

fn publish_native_table(
    session: &Session, plan: &CreatePlan, timeout_us: i64, closed: Option<&AtomicBool>,
) -> i32 {
    let request = &plan.relation;
    let publish = || -> table_access::Result<()> {
        let (expires, deadline) = publication_deadlines(timeout_us)?;
        let cancelled = || check_connected(closed);
        let mut writer = CatalogWriter::acquire(expires, cancelled)?;
        if request.tenant_id != LOCAL_TENANT_ID {
            return Err(table_access::Error::Engine(RETRY_SCHEMA));
        }
        let mut catalog = session.catalog().map_err(publication_error)?;
        if request.index_base_id == 0 {
            catalog.create_target(Some(&request.database), &request.table).map_err(publication_error)?;
        } else {
            catalog.authorize_index_create(request.database_id, request.index_base_id).map_err(publication_error)?;
        }
        let current = catalog.version();
        let mut cached_version = 0;
        check_storage(physical_schema_version(&mut cached_version))?;
        if current != cached_version {
            return Err(table_access::Error::Engine(RETRY_SCHEMA));
        }
        let barrier = if request.index_base_id != 0 {
            let mut barrier = transactions::WriteTransaction::begin(deadline)?;
            let mut statement = barrier.savepoint_statement()?;
            let ret = check_storage(lock_native_index_base(
                table_access::point_adapter::statement(&mut statement), request.index_base_id,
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
    let request = &plan.relation;
    let columns = request.columns.iter().map(|column| {
        let kind = match column.kind {
            NativeColumnType::Varbinary => ColumnKind::Varbinary,
            NativeColumnType::Utf8mb4GeneralCi => ColumnKind::Utf8mb4,
            other => ColumnKind::Signed(other.signed_width().ok_or(table_access::Error::InvalidArgument)?),
        };
        Ok(Column {
            id: column.id, name: &column.name, kind, length: column.size,
            key: column.key, nullable: column.nullable,
        })
    }).collect::<table_access::Result<Vec<_>>>()?;
    let mut preconditions = vec![Precondition::DatabaseVersion {
        id: request.database_id, version: request.database_version,
    }];
    let index_base_id = (request.index_base_id != 0).then_some(request.index_base_id);
    if let Some(id) = index_base_id {
        preconditions.push(Precondition::TableVersion { id, version: request.index_base_version });
    }
    let inline_columns = plan.inline_indexes.iter().map(|index| {
        let primary = columns.iter().find(|column| column.key).ok_or(table_access::Error::InvalidData)?;
        Ok([index_column(&columns[index.slot]), index_column(primary)])
    }).collect::<table_access::Result<Vec<_>>>()?;
    let mut objects = vec![ObjectChange::CreateRelation(RelationDefinition {
        database_id: request.database_id, user_id: request.user_id,
        name: &request.table, source_sql: &request.sql,
        base: index_base_id.map(BaseRelation::Existing), columns: &columns,
    })];
    objects.extend(plan.inline_indexes.iter().zip(&inline_columns).map(|(index, columns)| {
        ObjectChange::CreateRelation(RelationDefinition {
            database_id: request.database_id, user_id: request.user_id,
            name: &index.name, source_sql: b"",
            base: Some(BaseRelation::Created(0)), columns,
        })
    }));
    writer.publish(
        deadline,
        &ChangeSet {
            case_sensitive: request.case_mode == 0,
            preconditions: &preconditions,
            objects: &objects,
        },
        allocate_revision,
        |statement, relation| {
            let inline;
            let storage_request = if let Some(base_tablet) = relation.new_base_tablet_id {
                inline = inline_storage_request(request, relation, base_tablet)?;
                &inline
            } else {
                request
            };
            check_storage(create_native_tablet(table_access::point_adapter::statement(statement),
                storage_request, &relation.catalog_name(), relation.table_id, relation.tablet_id, relation.revision))?;
            if index_base_id.is_some() {
                backfill_native_index(statement, request, current, relation.table_id, relation.tablet_id, relation.revision)?;
            }
            Ok(())
        },
        before_commit,
    )
}


fn index_column<'a>(column: &Column<'a>) -> Column<'a> {
    Column {
        id: column.id, name: column.name, kind: column.kind,
        length: column.length, key: true, nullable: column.nullable,
    }
}

fn inline_storage_request(
    base: &NativeCreateTable, relation: &table_access::table_create::StagedRelation<'_, '_>, base_tablet: u64,
) -> table_access::Result<NativeCreateTable> {
    let index_base_id = relation.index_base_id.ok_or(table_access::Error::InvalidData)?;
    let columns = relation.definition.columns.iter().map(|column| {
        let kind = match column.kind {
            ColumnKind::Signed(width) => NativeColumnType::signed_column(width).0,
            ColumnKind::Varbinary => NativeColumnType::Varbinary,
            ColumnKind::Utf8mb4 => NativeColumnType::Utf8mb4GeneralCi,
        };
        NativeCreateColumn {
            id: column.id, name: column.name.to_vec(), kind,
            size: column.length, key: true, nullable: column.nullable,
        }
    }).collect();
    Ok(NativeCreateTable {
        tenant_id: base.tenant_id, user_id: base.user_id, case_mode: base.case_mode,
        catalog_version: base.catalog_version, database_id: base.database_id,
        database_version: base.database_version, database: base.database.clone(),
        table: relation.definition.name.to_vec(), sql: Vec::new(), columns,
        index_base_id, index_base_version: 0, index_base_tablet: base_tablet,
        index_key_slot: 0, index_base_layout: NativeRowLayout { columns: Vec::new(), key_columns: 0 },
    })
}
