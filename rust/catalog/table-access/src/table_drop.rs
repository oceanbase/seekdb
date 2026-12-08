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

use crate::catalog::{append_ddl_operations, DdlOperation};
use crate::table_create::{insert_fields, layouts};
use crate::CatalogTable::*;
use crate::FieldValue::Integer;
use crate::{checked, CatalogTable, Error, Result, Statement};

pub(crate) struct Relation {
    pub id: u64,
    pub database: u64,
    pub owner: u64,
    pub name: Vec<u8>,
    pub tablet: u64,
}

fn erase(statement: &mut Statement<'_>, targets: &[CatalogTable], id: i64) -> Result<()> {
    let targets = layouts(statement, targets)?;
    checked(statement.engine.as_mut().erase_catalog_prefix(&targets, id))
}

pub(crate) fn stage(
    statement: &mut Statement<'_>, relation: &Relation, revision: i64, sql: &[u8],
) -> Result<()> {
    let id = i64::try_from(relation.id).map_err(|_| Error::InvalidArgument)?;
    let owner = i64::try_from(relation.owner).map_err(|_| Error::InvalidArgument)?;
    let table = Integer(id);
    let version = Integer(revision);
    let deleted = Integer(1);

    let mut columns = Vec::new();
    statement.reader().scan_integer_prefix(ColumnDefinitions, id, &["column_id"], |row| {
        columns.push(row.integer(0)?.ok_or(Error::InvalidData)?);
        Ok(())
    })?;
    let history = layouts(statement, &[ColumnHistory])?;
    for column in columns {
        insert_fields(statement, &history, &[
            ("table_id", table), ("column_id", Integer(column)),
            ("schema_version", version), ("is_deleted", deleted),
        ])?;
    }
    let history = layouts(statement, &[TableHistory, TableHistoryByDataTable])?;
    insert_fields(statement, &history, &[
        ("table_id", table), ("schema_version", version),
        ("data_table_id", Integer(owner)), ("is_deleted", deleted),
    ])?;
    erase(statement, &[ColumnDefinitions, ColumnsByTableAndName, ColumnsByName], id)?;
    erase(statement, &[TableDefinitions, TablesByDataTable, TablesByDatabaseAndName, TablesByName], id)?;
    erase(statement, &[OriginalTableVersion], id)?;
    erase(statement, &[AutoIncrement], id)?;

    let index = owner != 0;
    append_ddl_operations(statement, [DdlOperation {
        version: revision,
        kind: if index { 18 } else { 2 },
        database: i64::try_from(relation.database).map_err(|_| Error::InvalidArgument)?,
        table: id,
        table_name: &relation.name,
        sql: if index { b"" } else { sql },
        ..Default::default()
    }])
}
