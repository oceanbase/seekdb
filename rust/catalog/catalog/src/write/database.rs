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

use table_access::catalog::{append_ddl_operations, timestamp_micros, DdlOperation};
use super::CatalogRows;
use table_access::{CatalogTable, Error, Result, Statement};
use table_access::FieldValue::{Bytes, Integer, TimestampMicros};

const LIVE_DATABASES: &[CatalogTable] = &[CatalogTable::Databases, CatalogTable::DatabasesByName];
const DATABASE_HISTORY: &[CatalogTable] = &[CatalogTable::DatabaseHistory];

pub(crate) fn create(statement: &mut Statement<'_>, definition: &DatabaseDefinition<'_>,
    id: u64, revision: i64) -> Result<()> {
    const ADD_DATABASE: i64 = 202;
    const UTF8MB4_GENERAL_CI: i64 = 45;
    let id = i64::try_from(id).map_err(|_| Error::InvalidData)?;
    let now = TimestampMicros(timestamp_micros()?);
    let definition_fields = [
        ("database_name", Bytes(definition.name)),
        ("database_id", Integer(id)),
        ("collation_type", Integer(UTF8MB4_GENERAL_CI)),
        ("comment", Bytes(b"")),
        ("read_only", Integer(0)),
        ("in_recyclebin", Integer(0)),
        ("gmt_create", now),
        ("gmt_modified", now),
    ];
    let current = CatalogRows::resolve(statement, LIVE_DATABASES)?;
    let history = CatalogRows::resolve(statement, DATABASE_HISTORY)?;
    current.insert(statement, &definition_fields)?;
    let mut history_fields = [("is_deleted", Integer(0)); 10];
    history_fields[..8].copy_from_slice(&definition_fields);
    history_fields[8] = ("schema_version", Integer(revision));
    history.insert(statement, &history_fields)?;
    append_ddl_operations(statement, [DdlOperation {
        version: revision, kind: ADD_DATABASE, database: id, sql: definition.source_sql,
        ..Default::default()
    }])
}

pub(crate) fn remove(statement: &mut Statement<'_>, id: u64, revision: i64, sql: &[u8]) -> Result<()> {
    const DEL_DATABASE: i64 = 204;
    let id = i64::try_from(id).map_err(|_| Error::InvalidArgument)?;
    CatalogRows::resolve(statement, LIVE_DATABASES)?.erase_prefix(statement, id)?;
    CatalogRows::resolve(statement, DATABASE_HISTORY)?.insert(statement, &[
        ("database_id", Integer(id)),
        ("schema_version", Integer(revision)),
        ("is_deleted", Integer(1)),
    ])?;
    append_ddl_operations(statement, [DdlOperation {
        version: revision, kind: DEL_DATABASE, database: id, sql,
        ..Default::default()
    }])
}
