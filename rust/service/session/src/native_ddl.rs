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

use sql_parser::{ColumnGeneration, ColumnPosition, DatabaseOption, IndexKind, IndexMethod, Node, NodeKind, TypeName};
use sql_types::{BinaryStringType, IntegerType};
use table_access::table_create::{self, ColumnKind, FIRST_USER_COLUMN_ID};

use crate::native_bridge::ffi::{
    NativeColumnType, NativeCreateColumn, NativeCreateTable, NativeRowLayout, acquire_ddl_serialization,
    allocate_native_schema_revision, create_native_tablet, lock_native_index_base, refresh_physical_catalog,
};
use crate::native_catalog::{
    Access, CatalogError, LOCAL_TENANT_ID, Session, current_catalog_version, name_matches, storage_column,
};
use crate::native_connection::{QUERY_INTERRUPTED, disconnected};
use crate::native_query::QueryError;
use crate::native_transaction::backfill_native_index;

const RETRY_LATER: i32 = -4023; // OB_EAGAIN
const RETRY_SCHEMA: i32 = -5627; // OB_SCHEMA_EAGAIN

pub(crate) fn bind_create(session: &Session, node: &Node, sql: &[u8]) -> Result<Option<NativeCreateTable>, QueryError> {
    let ddl = node.create_table().ok_or(QueryError::Unsupported)?;
    validate_table_options(&ddl)?;
    let mut catalog = session.catalog()?;
    let (database, table, occupied) = catalog.create_target(ddl.name.database.map(Node::as_text), ddl.name.table.as_text())?;
    let (tenant_id, user_id, case_mode) = catalog.ddl_identity();
    let columns = bind_columns(ddl.elements)?;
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
    let index = node.create_index().ok_or(QueryError::Unsupported)?;
    let mut keys = index.columns();
    let key = keys.next().ok_or(QueryError::Unsupported)?;
    let key_name = key.plain_name.ok_or(QueryError::Unsupported)?;
    if index.kind != IndexKind::Normal || index.method != IndexMethod::Default || index.partition.is_some()
        || !index.hints.is_empty() || !index.options().is_empty() || index.name.database.is_some()
        || keys.len() != 0 || key.prefix.is_some() || key.explicit_direction
    {
        return Err(QueryError::Unsupported);
    }
    let mut catalog = session.catalog()?;
    let base = catalog.resolve(index.table.database.map(Node::as_text), index.table.table.as_text(), Access::Index)?;
    let tablet = catalog.require_base_storage(&base, true)?;
    let name = index.name.table.as_text();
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

pub(crate) fn publish_native_table(request: &NativeCreateTable, closed: Option<&AtomicBool>) -> i32 {
    let mut deadline = 0;
    let mut cached_version = 0;
    let mut code = 0;
    let lease = acquire_ddl_serialization(&mut deadline, &mut cached_version, &mut code);
    if code != 0 {
        return code;
    }
    if lease.is_null() {
        return table_access::Error::Unexpected.code();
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
    let work = || {
        let check = |code| if code == 0 { Ok(()) } else { Err(table_access::Error::Engine(code)) };
        // Keep the base tablet locked until the committed index is visible to writers.
        let mut barrier = if request.index_base_id != 0 {
            let mut transaction = transactions::WriteTransaction::begin(deadline)?;
            let mut statement = transaction.savepoint_statement()?;
            let code = lock_native_index_base(table_access::point_adapter::statement(&mut statement), request.index_base_id);
            let finished = statement.finish(code == 0);
            // A victim is already aborted. Savepoint cleanup must still run,
            // but its abort status must not replace the lock operation's error.
            check(code)?;
            finished?;
            Some(transaction)
        } else {
            None
        };
        // An aborted MDS creation can leave a tablet queued for physical cleanup.
        // Commit identifier reservations before using them so retries never reuse it.
        let mut identifiers = transactions::WriteTransaction::begin(deadline)?;
        let (id, tablet) = table_access::catalog::reserve_relation_ids(&mut table_access::Statement::from_handle(identifiers.statement()?))?;
        identifiers.commit()?;
        let mut transaction = transactions::WriteTransaction::begin(deadline)?;
        let mut statement = transaction.savepoint_statement()?;
        let result = stage_relation(&mut statement, request, id, tablet);
        statement.finish(result.is_ok())?;
        result?;
        if disconnected(closed) {
            transaction.rollback()?;
            return Err(table_access::Error::Engine(QUERY_INTERRUPTED));
        }
        transaction.commit()?;
        let published = table_access::read_transaction(table_access::catalog::committed_schema_version)?;
        let result = loop {
            match refresh_physical_catalog(published, deadline) {
                RETRY_LATER | RETRY_SCHEMA => std::thread::sleep(std::time::Duration::from_millis(5)),
                code => break check(code),
            }
        };
        if let Some(barrier) = barrier.take() {
            barrier.rollback()?;
        }
        result
    };
    work().err().map_or(0, table_access::Error::code)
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

fn validate_table_options(ddl: &sql_parser::CreateTableSyntax<'_>) -> Result<(), QueryError> {
    if ddl.temporary || ddl.partition.is_some() || ddl.query.is_some() || !ddl.hints.is_empty()
        || ddl.options.iter().any(|option| !matches!(option.table_encoding_option(),
            Some(DatabaseOption::Charset(name)) if name.as_text().eq_ignore_ascii_case(b"utf8mb4"))
            && !matches!(option.table_encoding_option(),
                Some(DatabaseOption::Collation(name)) if native_collation(name.as_text())))
    {
        return Err(QueryError::Unsupported);
    }
    Ok(())
}

fn bind_columns(elements: &[Node]) -> Result<Vec<NativeCreateColumn>, QueryError> {
    let mut columns: Vec<NativeCreateColumn> = Vec::new();
    let mut explicit_nullable = Vec::new();
    let mut table_primary = None;
    for item in elements {
        if let Some(key) = item.table_primary_key() {
            let [name] = key.names else { return Err(QueryError::Unsupported); };
            if key.hash || key.comment.is_some() || table_primary.replace(name.as_text()).is_some() {
                return Err(QueryError::Unsupported);
            }
            continue;
        }
        let column = item.as_column_definition().ok_or(QueryError::Unsupported)?;
        if column.generation != ColumnGeneration::None || column.position != ColumnPosition::None {
            return Err(QueryError::Unsupported);
        }
        let [name] = sql_parser::name_parts(column.name) else { return Err(QueryError::Unsupported); };
        let name = name.as_text();
        if columns.iter().any(|column| name_matches(false, &column.name, name)) {
            return Err(QueryError::Unsupported);
        }
        let syntax = sql_parser::expression::type_syntax(column.data_type);
        let (kind, size) = match sql_parser::bind_integer_declaration(&syntax).map_err(|_| QueryError::Unsupported)? {
            Some(integer) => {
                let IntegerType::Signed(width) = integer.ty else { return Err(QueryError::Unsupported); };
                let (kind, size) = NativeColumnType::signed_column(width);
                (kind, integer.declared_display_width.map_or(size, |width| width as u32))
            }
            None => {
                if !syntax.has_length || syntax.argument_count != 1 || syntax.length == 0
                    || syntax.length > u64::from(BinaryStringType::MAX_VARBINARY_BYTES)
                {
                    return Err(QueryError::Unsupported);
                }
                let kind = match syntax.name {
                    TypeName::VarBinary => NativeColumnType::Varbinary,
                    TypeName::VarChar if !syntax.binary
                        && (!syntax.has_charset || syntax.charset.eq_ignore_ascii_case(b"utf8mb4"))
                        && (!syntax.has_collation || native_collation(syntax.collation)) => NativeColumnType::Utf8mb4GeneralCi,
                    _ => return Err(QueryError::Unsupported),
                };
                (kind, syntax.length as u32)
            }
        };
        let mut key = false;
        let mut nullable = true;
        let mut allow_null = false;
        for attribute in column.attributes {
            match attribute.kind() {
                NodeKind::NotNull if !allow_null => nullable = false,
                NodeKind::Nullable if nullable => allow_null = true,
                NodeKind::ColumnPrimaryKey if !key => key = true,
                NodeKind::Collation if kind == NativeColumnType::Utf8mb4GeneralCi && native_collation(attribute.as_text()) => (),
                _ => return Err(QueryError::Unsupported),
            }
        }
        explicit_nullable.push(allow_null);
        columns.push(NativeCreateColumn {
            id: FIRST_USER_COLUMN_ID + columns.len() as u64,
            name: name.to_vec(), kind, size, key, nullable,
        });
    }
    if let Some(name) = table_primary {
        if columns.iter().any(|column| column.key) {
            return Err(QueryError::Unsupported);
        }
        columns.iter_mut().find(|column| name_matches(false, &column.name, name))
            .ok_or(QueryError::UnknownColumn)?.key = true;
    }
    if columns.iter().filter(|column| column.key).count() != 1 {
        return Err(QueryError::Unsupported);
    }
    for (column, explicit_null) in columns.iter_mut().zip(explicit_nullable) {
        if column.key {
            if explicit_null || column.kind.signed_width().is_none() {
                return Err(QueryError::Unsupported);
            }
            column.nullable = false;
        }
    }
    Ok(columns)
}

fn native_collation(name: &[u8]) -> bool {
    name.eq_ignore_ascii_case(b"utf8mb4_general_ci")
}

#[cfg(test)]
mod tests {
    use super::*;
    use sql_parser::{parse, ParseMode, SqlMode, StackBounds};

    #[test]
    fn ordinary_create_binds_inline_and_table_primary_keys_in_declaration_order() {
        for sql in [
            b"CREATE TABLE ledger (memo VARCHAR(30) COLLATE utf8mb4_general_ci NULL, number INT PRIMARY KEY, raw VARBINARY(20), delta SMALLINT)".as_slice(),
            b"CREATE TABLE shipments (units SMALLINT, ref BIGINT, data VARBINARY(10), note VARCHAR(15), PRIMARY KEY(ref))".as_slice(),
        ] {
            let parsed = parse(sql, SqlMode::default(), ParseMode::Sql,
                StackBounds { low: 0, high: usize::MAX }).unwrap();
            let ddl = parsed.root().create_table().unwrap();
            validate_table_options(&ddl).unwrap_or_else(|_| {
                panic!("cannot admit table definition {}", String::from_utf8_lossy(sql))
            });
            let columns = bind_columns(ddl.elements)
                .unwrap_or_else(|_| panic!("cannot bind {}", String::from_utf8_lossy(sql)));
            assert_eq!(columns.len(), 4);
            assert!(columns[1].key && !columns[1].nullable);
        }
    }
}
