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

use sql_parser::{ColumnGeneration, ColumnPosition, DatabaseOption, Node, NodeKind, TypeName};
use sql_types::{BinaryStringType, IntegerType, IntegerWidth};

use crate::native_bridge::ffi::{NativeColumnType, NativeCreateColumn, NativeCreateTable, stage_native_table};
use crate::native_catalog::{CatalogError, Session, name_matches};
use crate::native_query::QueryError;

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
    }))
}

pub(crate) fn persist_native_table(request: &NativeCreateTable, deadline: i64) -> i32 {
    let work = || {
        let mut transaction = table_access::WriteTransaction::begin(deadline)?;
        let mut statement = transaction.savepoint_statement()?;
        let (id, tablet) = table_access::catalog::reserve_relation_ids(&mut statement.as_storage())?;
        let code = stage_native_table(table_access::point_adapter::statement(&mut statement), request, id, tablet);
        statement.finish(code == 0)?;
        if code != 0 {
            return Err(table_access::Error::Engine(code));
        }
        transaction.commit()
    };
    work().err().map_or(0, table_access::Error::code)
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
                let (kind, size) = match integer.ty {
                    IntegerType::Signed(IntegerWidth::Bits16) => (NativeColumnType::Signed16, 6),
                    IntegerType::Signed(IntegerWidth::Bits32) => (NativeColumnType::Signed32, 11),
                    IntegerType::Signed(IntegerWidth::Bits64) => (NativeColumnType::Signed64, 20),
                    _ => return Err(QueryError::Unsupported),
                };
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
        columns.push(NativeCreateColumn { name: name.to_vec(), kind, size, key, nullable });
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
            if explicit_null || !matches!(column.kind, NativeColumnType::Signed16 | NativeColumnType::Signed32 | NativeColumnType::Signed64) {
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
