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

//! Stored object identities used by database lifecycle and schema caches.

use crate::catalog::{visit_schema_history, visit_schema_revisions};
use crate::read::{copy_text, Revision};
use crate::{relations, CatalogTable, Error, ProjectedRow, ReadStatement, Result};

pub struct Definition<'a> {
    pub id: u64,
    pub version: i64,
    pub database: u64,
    pub name: &'a [u8],
}

pub struct Outline<'a> {
    pub signature: &'a [u8],
    pub sql_id: &'a [u8],
    pub format_sql_id: &'a [u8],
    pub formatted: bool,
}

pub struct Routine<'a> {
    pub package: u64,
    pub overload: u64,
    pub kind: i64,
    pub privilege_user: &'a [u8],
}

fn visit_definitions(
    statement: &ReadStatement<'_>,
    table: CatalogTable,
    fields: &[&str],
    version: i64,
    ids: Option<&[u64]>,
    mut consume: impl FnMut(Definition<'_>, &ProjectedRow<'_>, bool) -> Result<()>,
) -> Result<()> {
    visit_schema_history(
        statement,
        table,
        fields,
        version,
        ids,
        |id, revision, row, newest| {
            let definition = Definition {
                id,
                version: revision,
                database: row.integer(3)?.ok_or(Error::NullValue)? as u64,
                name: row.bytes(4)?.ok_or(Error::NullValue)?,
            };
            consume(definition, &row, newest)
        },
    )
}

pub fn visit_outlines(
    statement: &ReadStatement<'_>,
    version: i64,
    ids: Option<&[u64]>,
    mut visit: impl FnMut(Definition<'_>, Outline<'_>) -> Result<()>,
) -> Result<()> {
    let fields = [
        "outline_id",
        "schema_version",
        "is_deleted",
        "database_id",
        "name",
        "signature",
        "sql_id",
        "format_sql_id",
        "format_outline",
    ];
    visit_definitions(
        statement,
        CatalogTable::OutlineHistory,
        &fields,
        version,
        ids,
        |definition, row, newest| {
            let outline = Outline {
                signature: row.bytes(5)?.ok_or(Error::NullValue)?,
                sql_id: row.bytes(6)?.unwrap_or_default(),
                format_sql_id: row.bytes(7)?.unwrap_or_default(),
                formatted: row.integer(8)?.unwrap_or_default() != 0,
            };
            if newest {
                visit(definition, outline)?;
            }
            Ok(())
        },
    )
}

pub fn visit_routines(
    statement: &ReadStatement<'_>,
    version: i64,
    ids: Option<&[u64]>,
    mut visit: impl FnMut(Definition<'_>, Routine<'_>) -> Result<()>,
) -> Result<()> {
    let fields = [
        "routine_id",
        "schema_version",
        "is_deleted",
        "database_id",
        "routine_name",
        "package_id",
        "overload",
        "routine_type",
        "priv_user",
    ];
    visit_definitions(
        statement,
        CatalogTable::RoutineHistory,
        &fields,
        version,
        ids,
        |definition, row, newest| {
            let routine = Routine {
                package: row.integer(5)?.ok_or(Error::NullValue)? as u64,
                overload: row.integer(6)?.ok_or(Error::NullValue)? as u64,
                kind: row.integer(7)?.ok_or(Error::NullValue)?,
                privilege_user: row.bytes(8)?.unwrap_or_default(),
            };
            if newest {
                visit(definition, routine)?;
            }
            Ok(())
        },
    )
}

pub fn visit_packages(
    statement: &ReadStatement<'_>,
    version: i64,
    ids: Option<&[u64]>,
    mut visit: impl FnMut(Definition<'_>, i64) -> Result<()>,
) -> Result<()> {
    let fields = [
        "package_id",
        "schema_version",
        "is_deleted",
        "database_id",
        "package_name",
        "type",
    ];
    visit_definitions(
        statement,
        CatalogTable::PackageHistory,
        &fields,
        version,
        ids,
        |definition, row, newest| {
            let kind = row.integer(5)?.ok_or(Error::NullValue)?;
            if newest {
                visit(definition, kind)?;
            }
            Ok(())
        },
    )
}

pub fn visit_triggers(
    statement: &ReadStatement<'_>,
    version: i64,
    ids: Option<&[u64]>,
    mut visit: impl FnMut(Definition<'_>) -> Result<()>,
) -> Result<()> {
    let fields = [
        "trigger_id",
        "schema_version",
        "is_deleted",
        "database_id",
        "trigger_name",
    ];
    visit_definitions(
        statement,
        CatalogTable::TriggerHistory,
        &fields,
        version,
        ids,
        |definition, _, newest| {
            if newest {
                visit(definition)?;
            }
            Ok(())
        },
    )
}

pub fn visit_mock_fk_parents(
    statement: &ReadStatement<'_>,
    version: i64,
    ids: Option<&[u64]>,
    mut visit: impl FnMut(Definition<'_>) -> Result<()>,
) -> Result<()> {
    let fields = [
        "mock_fk_parent_table_id",
        "schema_version",
        "is_deleted",
        "database_id",
        "mock_fk_parent_table_name",
    ];
    visit_schema_revisions(
        statement,
        CatalogTable::MockForeignKeyParentHistory,
        &fields,
        version,
        ids,
        |id, version, row, deleted, newest| {
            let database = row.integer(3)?.ok_or(Error::NullValue)? as u64;
            if !deleted {
                let name = row.bytes(4)?.ok_or(Error::NullValue)?;
                if newest {
                    visit(Definition {
                        id,
                        version,
                        database,
                        name,
                    })?;
                }
            }
            Ok(())
        },
    )
}

pub struct MockForeignKeyParent {
    pub id: u64,
    pub version: i64,
    pub database: u64,
    pub name: Vec<u8>,
    pub columns: Vec<MockParentColumn>,
    pub foreign_keys: Vec<relations::ForeignKey>,
}

pub struct MockParentColumn {
    pub id: u64,
    pub name: Vec<u8>,
}

/// Read complete mock parents in the storage statement that requested them.
pub fn read_mock_parent_catalogs(
    statement: &ReadStatement<'_>,
    cutoff: i64,
    ids: &[u64],
) -> Result<Vec<MockForeignKeyParent>> {
    let mut parents = Vec::new();
    visit_mock_fk_parents(statement, cutoff, Some(ids), |row| {
        parents.try_reserve(1).map_err(|_| Error::OutOfMemory)?;
        parents.push(MockForeignKeyParent {
            id: row.id,
            version: row.version,
            database: row.database,
            name: copy_text(row.name)?,
            columns: Vec::new(),
            foreign_keys: Vec::new(),
        });
        Ok(())
    })?;
    for parent in &mut parents {
        parent.columns = mock_parent_columns(statement, parent.id as i64, cutoff)?;
        parent.foreign_keys = relations::foreign_keys(statement, parent.id, cutoff)?;
    }
    Ok(parents)
}

fn mock_parent_columns(
    statement: &ReadStatement<'_>,
    owner: i64,
    cutoff: i64,
) -> Result<Vec<MockParentColumn>> {
    statement.collect_latest_per_key(
        CatalogTable::MockForeignKeyParentColumnHistory,
        owner,
        &[
            "parent_column_id",
            "schema_version",
            "is_deleted",
            "parent_column_name",
        ],
        |row| {
            if row.integer(1)?.ok_or(Error::NullValue)? > cutoff {
                return Ok(None);
            }
            let key = row.integer(0)?.ok_or(Error::NullValue)? as u64;
            let deleted = row.integer(2)?.ok_or(Error::NullValue)? != 0;
            let name = row.bytes(3)?.ok_or(Error::NullValue)?;
            let value = if deleted {
                None
            } else {
                Some(MockParentColumn {
                    id: key,
                    name: copy_text(name)?,
                })
            };
            Ok(Some(Revision { key, value }))
        },
    )
}

pub struct AiModel<'a> {
    pub id: u64,
    pub version: i64,
    pub kind: i64,
    pub name: &'a [u8],
    pub model_name: &'a [u8],
}

pub fn visit_ai_models(
    statement: &ReadStatement<'_>,
    version: i64,
    ids: Option<&[u64]>,
    mut visit: impl FnMut(AiModel<'_>) -> Result<()>,
) -> Result<()> {
    let fields = [
        "model_id",
        "schema_version",
        "is_deleted",
        "type",
        "name",
        "model_name",
    ];
    visit_schema_history(
        statement,
        CatalogTable::AiModelHistory,
        &fields,
        version,
        ids,
        |id, version, row, newest| {
            let model = AiModel {
                id,
                version,
                kind: row.integer(3)?.ok_or(Error::NullValue)?,
                name: row.bytes(4)?.ok_or(Error::NullValue)?,
                model_name: row.bytes(5)?.ok_or(Error::NullValue)?,
            };
            if newest {
                visit(model)?;
            }
            Ok(())
        },
    )
}
