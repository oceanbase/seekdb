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

//! Directory tuples for the native single-table DDL path.

use catalog_metadata::change::RelationDefinition;
use catalog_metadata::column_history::ColumnKind;
use sql_types::IntegerWidth;
use std::borrow::Cow;

use crate::bridge::ffi::CatalogLayout;
use crate::catalog::{append_ddl_operations, timestamp_micros, DdlOperation};
use crate::tables::live_table_version;
use crate::CatalogTable::*;
use crate::FieldValue::{Bytes, Integer, Null, TimestampMicros, Unsigned};
use crate::{checked, CatalogTable, Error, FieldValue, Result, Statement};

fn catalog_type(kind: ColumnKind) -> Result<(i64, i64)> {
    const BINARY: i64 = 63;
    const UTF8MB4_GENERAL_CI: i64 = 45;
    const VARCHAR: i64 = 22;
    const CHAR: i64 = 23;
    Ok(match kind {
        ColumnKind::Signed(width) => {
            let kind = match width {
                IntegerWidth::Bits8 => 1,
                IntegerWidth::Bits16 => 2,
                IntegerWidth::Bits24 => 3,
                IntegerWidth::Bits32 => 4,
                IntegerWidth::Bits64 => 5,
            };
            (kind, BINARY)
        }
        ColumnKind::Varbinary => (VARCHAR, BINARY),
        ColumnKind::Utf8mb4 => (VARCHAR, UTF8MB4_GENERAL_CI),
        ColumnKind::Utf8mb4Char => (CHAR, UTF8MB4_GENERAL_CI),
        ColumnKind::Other => return Err(Error::InvalidArgument),
    })
}

pub struct StagedRelation<'a> {
    pub table_id: u64,
    pub tablet_id: u64,
    pub revision: i64,
    pub definition: &'a RelationDefinition,
}
impl StagedRelation<'_> {
    pub fn catalog_name(&self) -> Cow<'_, [u8]> {
        if let Some(base) = self.definition.base {
            let mut name = format!("__idx_{}_", base.0).into_bytes();
            name.extend_from_slice(&self.definition.name);
            Cow::Owned(name)
        } else {
            Cow::Borrowed(&self.definition.name)
        }
    }
}

/// Write the table and column definitions before the caller creates the tablet.
/// The publication owns the transaction and final catalog marker.
pub(crate) fn stage(statement: &mut Statement<'_>, relation: &StagedRelation<'_>) -> Result<()> {
    let name = relation.catalog_name();
    let table_id = integer_id(relation.table_id)?;
    let database_id = integer_id(relation.definition.database_id)?;
    let user_id = integer_id(relation.definition.user_id)?;
    let data_table_id = integer_id(relation.definition.base.map_or(0, |id| id.0))?;
    let tablet_id = integer_id(relation.tablet_id)?;
    let revision = Integer(relation.revision);
    let is_index = relation.definition.base.is_some();
    let autoincrement = relation.definition.columns.iter()
        .find(|column| column.storage.autoincrement).map_or(0, |column| column.id);
    let max_column_id = relation.definition
        .columns
        .iter()
        .map(|column| column.storage.id)
        .max()
        .ok_or(Error::InvalidArgument)?;

    let tables = layouts(
        statement,
        &[
            TableDefinitions,
            TablesByDataTable,
            TablesByDatabaseAndName,
            TablesByName,
        ],
    )?;
    let table_history = layouts(statement, &[TableHistory, TableHistoryByDataTable])?;
    let columns = layouts(
        statement,
        &[ColumnDefinitions, ColumnsByTableAndName, ColumnsByName],
    )?;
    let column_history = layouts(statement, &[ColumnHistory])?;
    let origins = layouts(statement, &[OriginalTableVersion])?;
    let empty = Bytes(b"");
    let zero = Integer(0);
    let one = Integer(1);
    let absent = Integer(-1);

    let mut table_fields = vec![
        ("table_id", Integer(table_id)),
        ("table_name", Bytes(&name)),
        ("database_id", Integer(database_id)),
        ("table_type", Integer(if is_index { 5 } else { 3 })),
        ("load_type", zero),
        ("def_type", one),
        ("rowkey_column_num", Integer(if is_index { 2 } else { 1 })),
        ("index_column_num", Integer(i64::from(is_index))),
        ("max_used_column_id", Integer(integer_id(max_column_id)?)),
        ("session_id", zero),
        ("tablet_size", Integer(128 * 1024 * 1024)),
        ("pctfree", Integer(10)),
        ("autoinc_column_id", Integer(autoincrement)),
        ("auto_increment", Unsigned(1)),
        ("read_only", zero),
        ("rowkey_split_pos", zero),
        ("compress_func_name", Bytes(b"none")),
        ("index_attributes_set", zero),
        ("comment", empty),
        ("block_size", Integer(16 * 1024)),
        ("collation_type", Integer(45)),
        ("data_table_id", Integer(data_table_id)),
        ("index_status", Integer(if is_index { 2 } else { 1 })),
        ("progressive_merge_num", zero),
        ("index_type", Integer(i64::from(is_index))),
        ("index_using_type", zero),
        ("part_level", zero),
        ("part_func_type", zero),
        ("part_func_expr", empty),
        ("part_num", one),
        ("sub_part_func_type", zero),
        ("sub_part_func_expr", empty),
        ("sub_part_num", zero),
        ("schema_version", revision),
        ("view_definition", empty),
        ("view_check_option", zero),
        ("view_is_updatable", zero),
        ("parser_name", Null),
        ("partition_status", zero),
        ("partition_schema_version", zero),
        ("pk_comment", empty),
        ("row_store_type", Bytes(b"encoding_row_store")),
        ("store_format", Bytes(b"DYNAMIC")),
        ("progressive_merge_round", one),
        ("table_mode", zero),
        ("tablespace_id", absent),
        ("sub_part_template_flags", zero),
        ("dop", one),
        ("character_set_client", zero),
        ("collation_connection", zero),
        ("association_table_id", absent),
        ("define_user_id", Integer(user_id)),
        ("max_dependency_version", absent),
        ("tablet_id", Integer(tablet_id)),
        ("object_status", one),
        ("table_flags", zero),
        ("truncate_version", absent),
        ("name_generated_type", zero),
        ("lob_inrow_threshold", Integer(4096)),
        ("auto_increment_cache_size", zero),
        ("index_params", empty),
        ("micro_index_clustered", zero),
        ("parser_properties", empty),
        ("semistruct_encoding_type", zero),
    ];
    insert_fields(statement, &tables, &table_fields)?;
    table_fields.push(("is_deleted", zero));
    insert_fields(statement, &table_history, &table_fields)?;

    let mut previous = zero;
    for (slot, column) in relation.definition.columns.iter().enumerate() {
        let (data_type, collation) = catalog_type(column.data_type)?;
        let length = match column.data_type {
            ColumnKind::Signed(_) => 0,
            ColumnKind::Varbinary | ColumnKind::Utf8mb4 | ColumnKind::Utf8mb4Char => i64::from(column.size),
            ColumnKind::Other => return Err(Error::InvalidArgument),
        };
        let id = Integer(integer_id(column.storage.id)?);
        let rowkey_position = column.key_position;
        let now = TimestampMicros(timestamp_micros()?);
        let mut fields = vec![
            ("table_id", Integer(table_id)),
            ("column_id", id),
            ("column_name", Bytes(&column.name)),
            ("rowkey_position", Integer(rowkey_position)),
            ("index_position", Integer(i64::from(is_index && slot == 0))),
            ("partition_key_position", zero),
            ("data_type", Integer(data_type)),
            ("data_length", Integer(length)),
            ("data_precision", Integer(i64::from(column.storage.precision))),
            ("data_scale", Integer(i64::from(column.storage.scale))),
            ("zero_fill", zero),
            ("nullable", Integer(i64::from(column.nullable))),
            ("autoincrement", Integer(i64::from(column.storage.autoincrement))),
            ("is_hidden", zero),
            ("on_update_current_timestamp", zero),
            ("orig_default_value_v2", if column.storage.has_original_default {
                Bytes(&column.storage.original_default)
            } else { Null }),
            ("cur_default_value_v2", if column.storage.has_current_default {
                Bytes(&column.storage.current_default)
            } else { Null }),
            ("cur_default_value", Null),
            ("order_in_rowkey", zero),
            ("collation_type", Integer(collation)),
            ("comment", empty),
            ("schema_version", revision),
            ("column_flags", zero),
            ("extended_type_info", Null),
            ("prev_column_id", previous),
            ("srs_id", Integer(-32)),
            ("udt_set_id", zero),
            ("sub_data_type", zero),
            ("skip_index_attr", zero),
            ("lob_chunk_size", Integer(256 * 1024)),
            ("local_session_vars", Null),
            ("gmt_create", now),
            ("gmt_modified", now),
        ];
        insert_fields(statement, &columns, &fields)?;
        fields.push(("is_deleted", zero));
        insert_fields(statement, &column_history, &fields)?;
        previous = id;
    }

    if autoincrement != 0 {
        crate::auto_increment::create(statement, table_id, autoincrement)?;
    }

    const CREATE_TABLE: i64 = 4;
    const CREATE_INDEX: i64 = 20;
    append_ddl_operations(
        statement,
        [DdlOperation {
            version: relation.revision,
            kind: if is_index { CREATE_INDEX } else { CREATE_TABLE },
            user: user_id,
            database: database_id,
            table: table_id,
            table_name: &name,
            sql: &relation.definition.source_sql,
            ..Default::default()
        }],
    )?;
    let now = TimestampMicros(timestamp_micros()?);
    insert_fields(
        statement,
        &origins,
        &[
            ("table_id", Integer(table_id)),
            ("ori_schema_version", revision),
            ("gmt_create", now),
            ("gmt_modified", now),
        ],
    )
}

fn integer_id(id: u64) -> Result<i64> {
    i64::try_from(id).map_err(|_| Error::InvalidData)
}

pub(crate) fn layouts(statement: &Statement<'_>, tables: &[CatalogTable]) -> Result<Vec<CatalogLayout>> {
    let reader = statement.reader();
    tables
        .iter()
        .map(|&table| {
            Ok(CatalogLayout {
                table: table as u64,
                version: live_table_version(&reader, table)?,
            })
        })
        .collect()
}

pub(crate) fn insert_fields(
    statement: &mut Statement<'_>,
    layouts: &[CatalogLayout],
    fields: &[(&str, FieldValue<'_>)],
) -> Result<()> {
    let fields: Vec<_> = fields.iter().copied().map(Into::into).collect();
    checked(
        statement
            .engine
            .as_mut()
            .insert_catalog_fields(layouts, &fields),
    )
}
