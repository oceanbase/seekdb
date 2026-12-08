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

//! Store database definitions and their journal entries.

use catalog_metadata::change::DatabaseDefinition;

use crate::catalog::{append_ddl_operations, timestamp_micros, DdlOperation};
use crate::tables::live_table_version;
use crate::{CatalogTable, Error, Result, Statement};
use crate::FieldValue::{Bytes, Integer, TimestampMicros};

pub(crate) fn stage(statement: &mut Statement<'_>, definition: &DatabaseDefinition<'_>,
    id: u64, revision: i64) -> Result<()> {
    const ADD_DATABASE: i64 = 202;
    const UTF8MB4_GENERAL_CI: i64 = 45;
    let id = i64::try_from(id).map_err(|_| Error::InvalidData)?;
    let now = TimestampMicros(timestamp_micros()?);
    let name_key = [("database_name", Bytes(definition.name)), ("database_id", Integer(id))];
    let definition_fields = [
        name_key[0],
        name_key[1],
        ("collation_type", Integer(UTF8MB4_GENERAL_CI)),
        ("comment", Bytes(b"")),
        ("read_only", Integer(0)),
        ("in_recyclebin", Integer(0)),
        ("gmt_create", now),
        ("gmt_modified", now),
    ];
    let reader = statement.reader();
    let current = live_table_version(&reader, CatalogTable::Databases)?;
    let by_name = live_table_version(&reader, CatalogTable::DatabasesByName)?;
    let history = live_table_version(&reader, CatalogTable::DatabaseHistory)?;
    statement.insert_tuple(CatalogTable::Databases, current, definition_fields)?;
    statement.insert_tuple(CatalogTable::DatabasesByName, by_name, name_key)?;
    let mut history_fields = [("is_deleted", Integer(0)); 10];
    history_fields[..8].copy_from_slice(&definition_fields);
    history_fields[8] = ("schema_version", Integer(revision));
    statement.insert_tuple(CatalogTable::DatabaseHistory, history, history_fields)?;
    append_ddl_operations(statement, [DdlOperation {
        version: revision, kind: ADD_DATABASE, database: id, sql: definition.source_sql,
        ..Default::default()
    }])
}
