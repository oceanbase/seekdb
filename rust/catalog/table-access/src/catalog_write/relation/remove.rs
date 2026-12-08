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

//! Remove live catalog tuples and publish versioned relation tombstones.

use catalog_metadata::change::RelationRemoval;

use crate::catalog::{append_ddl_operations, append_tablet_tombstones, delete_tablet_mappings, DdlOperation};
use crate::catalog_write::CatalogRows;
use crate::CatalogTable::{AutoIncrement, ColumnDefinitions};
use crate::FieldValue::Integer;
use crate::{Error, Result, Statement};
use super::{COLUMN_REVISIONS, LIVE_COLUMNS, LIVE_RELATIONS, ORIGINAL_VERSION, RELATION_HISTORY};

pub(crate) fn stage(
    statement: &mut Statement<'_>, relation: &RelationRemoval, revision: i64, sql: &[u8],
) -> Result<()> {
    let id = i64::try_from(relation.id.0).map_err(|_| Error::InvalidArgument)?;
    let owner = i64::try_from(relation.base.map_or(0, |id| id.0)).map_err(|_| Error::InvalidArgument)?;
    let table = Integer(id);
    let version = Integer(revision);
    let deleted = Integer(1);

    let mut columns = Vec::new();
    statement.reader().scan_integer_prefix(ColumnDefinitions, id, &["column_id"], |row| {
        columns.push(row.integer(0)?.ok_or(Error::InvalidData)?);
        Ok(())
    })?;
    let history = CatalogRows::resolve(statement, COLUMN_REVISIONS)?;
    for column in columns {
        history.insert(statement, &[
            ("table_id", table), ("column_id", Integer(column)),
            ("schema_version", version), ("is_deleted", deleted),
        ])?;
    }
    let history = CatalogRows::resolve(statement, RELATION_HISTORY)?;
    history.insert(statement, &[
        ("table_id", table), ("schema_version", version),
        ("data_table_id", Integer(owner)), ("is_deleted", deleted),
    ])?;
    CatalogRows::resolve(statement, LIVE_COLUMNS)?.erase_prefix(statement, id)?;
    CatalogRows::resolve(statement, LIVE_RELATIONS)?.erase_prefix(statement, id)?;
    CatalogRows::resolve(statement, ORIGINAL_VERSION)?.erase_prefix(statement, id)?;
    CatalogRows::resolve(statement, &[AutoIncrement])?.erase_prefix(statement, id)?;

    let index = owner != 0;
    append_ddl_operations(statement, [DdlOperation {
        version: revision,
        kind: if index { 18 } else { 2 },
        database: i64::try_from(relation.database).map_err(|_| Error::InvalidArgument)?,
        table: id,
        table_name: &relation.name,
        sql: if index { b"" } else { sql },
        ..Default::default()
    }])?;

    let tablets = [relation.tablet];
    delete_tablet_mappings(statement, &tablets)?;
    append_tablet_tombstones(statement, revision, &tablets)
}
