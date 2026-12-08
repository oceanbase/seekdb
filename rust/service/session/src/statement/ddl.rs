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

use std::sync::{Condvar, Mutex, atomic::AtomicBool};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use sql_parser::Node;
use table_access::table_create::{self, ColumnKind, FIRST_USER_COLUMN_ID};

use crate::native_bridge::ffi::{
    NativeColumnType, NativeCreateColumn, NativeCreateTable, NativeRowLayout,
    allocate_native_schema_revision, create_native_tablet, lock_native_index_base,
    physical_schema_version, refresh_physical_catalog,
};
use crate::native_catalog::{
    Access, CatalogError, LOCAL_TENANT_ID, Session, current_catalog_version, name_matches, storage_column,
};
use crate::native_connection::{QUERY_INTERRUPTED, disconnected};
use super::QueryError;
use crate::native_transaction::backfill_native_index;

const RETRY_LATER: i32 = -4023; // OB_EAGAIN
const RETRY_SCHEMA: i32 = -5627; // OB_SCHEMA_EAGAIN
const TIMEOUT: i32 = -4012; // OB_TIMEOUT

// The formal service owns a single writable catalog. Serialize version
// validation, commit and refresh across all its SQL workers.
static PUBLISH_HELD: Mutex<bool> = Mutex::new(false);
static PUBLISH_RELEASED: Condvar = Condvar::new();

struct PublicationLease;

impl PublicationLease {
    fn acquire(deadline: Instant, closed: Option<&AtomicBool>) -> Result<Self, i32> {
        let mut held = PUBLISH_HELD.lock().unwrap();
        loop {
            if disconnected(closed) {
                return Err(QUERY_INTERRUPTED);
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(TIMEOUT);
            }
            if !*held {
                *held = true;
                return Ok(Self);
            }
            // Disconnect is an atomic signal and does not notify this condition variable.
            (held, _) = PUBLISH_RELEASED.wait_timeout(held, left.min(Duration::from_millis(5))).unwrap();
        }
    }
}

impl Drop for PublicationLease {
    fn drop(&mut self) {
        *PUBLISH_HELD.lock().unwrap() = false;
        PUBLISH_RELEASED.notify_one();
    }
}

pub(crate) fn bind_create(session: &Session, node: &Node, sql: &[u8]) -> Result<Option<NativeCreateTable>, QueryError> {
    let ddl = sql_binding::ddl::create_table(node).ok_or(QueryError::Unsupported)?;
    let mut catalog = session.catalog()?;
    let (database, table, occupied) = catalog.create_target(ddl.name.database.map(Node::as_text), ddl.name.table.as_text())?;
    let (tenant_id, user_id, case_mode) = catalog.ddl_identity();
    let columns = sql_binding::ddl::bind_columns(ddl.elements).map_err(|error| match error {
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
    }).collect();
    if occupied {
        return if ddl.if_not_exists { Ok(None) } else { Err(CatalogError::Engine(-5020).into()) };
    }
    Ok(Some(NativeCreateTable {
        tenant_id, user_id, case_mode, catalog_version: catalog.version(),
        database_id: database.id, database_version: database.version, database: database.name,
        table, sql: sql.to_vec(), columns,
        index_base_id: 0, index_base_version: 0, index_base_tablet: 0, index_key_slot: 0,
        index_base_layout: NativeRowLayout { columns: Vec::new(), key_columns: 0 },
    }))
}

pub(crate) fn bind_create_index(session: &Session, node: &Node, sql: &[u8]) -> Result<Option<NativeCreateTable>, QueryError> {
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
    Ok(Some(NativeCreateTable {
        tenant_id, user_id, case_mode, catalog_version: catalog.version(),
        database_id: base.database_id(), database_version: base.database_version(), database: base.names().0.to_vec(),
        table: name.to_vec(), sql: sql.to_vec(), columns: index_columns,
        index_base_id: base.id(), index_base_version: base.version(), index_base_tablet: tablet,
        index_key_slot: slot, index_base_layout: NativeRowLayout {
            columns: columns.iter().map(storage_column).collect(), key_columns: 1,
        },
    }))
}

pub(crate) fn publish_native_table(
    request: &NativeCreateTable, timeout_us: i64, closed: Option<&AtomicBool>,
) -> i32 {
    let expires = Instant::now() + Duration::from_micros(timeout_us.max(0) as u64);
    let deadline = SystemTime::now().duration_since(UNIX_EPOCH).ok()
        .and_then(|now| i64::try_from(now.as_micros()).ok())
        .and_then(|now| now.checked_add(timeout_us));
    let Some(deadline) = deadline else { return table_access::Error::Unexpected.code(); };
    let _publication = match PublicationLease::acquire(expires, closed) {
        Ok(lease) => lease,
        Err(code) => return code,
    };
    let mut cached_version = 0;
    let code = physical_schema_version(&mut cached_version);
    if code != 0 {
        return code;
    }
    match current_catalog_version() {
        Ok(version) if request.tenant_id == LOCAL_TENANT_ID
            && request.catalog_version == version && version == cached_version => (),
        Err(CatalogError::Engine(code)) => return code,
        _ => return RETRY_SCHEMA,
    }
    persist_native_table(request, deadline, closed)
}

fn persist_native_table(request: &NativeCreateTable, deadline: i64, closed: Option<&AtomicBool>) -> i32 {
    let lock = (request.index_base_id != 0).then_some(
        |statement: &mut transactions::SavepointStatement<'_>| {
            let code = lock_native_index_base(
                table_access::point_adapter::statement(statement), request.index_base_id,
            );
            if code == 0 { Ok(()) } else { Err(table_access::Error::Engine(code)) }
        },
    );
    table_create::publish_relation(
        deadline,
        lock,
        |statement, id, tablet| stage_relation(statement, request, id, tablet),
        || if disconnected(closed) { Err(table_access::Error::Engine(QUERY_INTERRUPTED)) } else { Ok(()) },
        |published| loop {
            match refresh_physical_catalog(published, deadline) {
                RETRY_LATER | RETRY_SCHEMA => std::thread::sleep(std::time::Duration::from_millis(5)),
                0 => break Ok(()),
                code => break Err(table_access::Error::Engine(code)),
            }
        },
    ).err().map_or(0, table_access::Error::code)
}

fn stage_relation(
    statement: &mut transactions::SavepointStatement<'_>,
    request: &NativeCreateTable,
    id: u64,
    tablet: u64,
) -> table_access::Result<()> {
    let check = |code| if code == 0 { Ok(()) } else { Err(table_access::Error::Engine(code)) };
    let columns = request.columns.iter().map(|column| {
        let kind = match column.kind {
            NativeColumnType::Varbinary => ColumnKind::Varbinary,
            NativeColumnType::Utf8mb4GeneralCi => ColumnKind::Utf8mb4,
            other => ColumnKind::Signed(other.signed_width().ok_or(table_access::Error::InvalidArgument)?),
        };
        Ok(table_create::Column {
            id: column.id, name: &column.name, kind, length: column.size,
            key: column.key, nullable: column.nullable,
        })
    }).collect::<table_access::Result<Vec<_>>>()?;
    let mut revision = 0;
    check(allocate_native_schema_revision(&mut revision))?;
    let relation = table_create::Relation {
        table_id: id, tablet_id: tablet, revision, database_id: request.database_id,
        user_id: request.user_id, name: &request.table, source_sql: &request.sql,
        index_base_id: (request.index_base_id != 0).then_some(request.index_base_id),
        columns: &columns,
    };
    table_create::stage(&mut table_access::Statement::from_handle(statement.handle()), &relation)?;
    check(create_native_tablet(table_access::point_adapter::statement(statement),
        request, &relation.catalog_name(), id, tablet, revision))?;
    let mut end_revision = 0;
    check(allocate_native_schema_revision(&mut end_revision))?;
    table_access::catalog::finish_catalog_change(&mut table_access::Statement::from_handle(statement.handle()), end_revision)?;
    if request.index_base_id != 0 {
        backfill_native_index(statement, request, id, tablet, revision)?;
    }
    Ok(())
}
