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

//! Relations visible on an object at a published catalog version.

use std::collections::HashMap;

use crate::read::copy_text;
use crate::{CatalogTable, Error, ProjectedRow, ReadStatement, Result};

const CONSTRAINT_HISTORY_FIELDS: &[&str] =
    &["constraint_id", "schema_version", "is_deleted", "table_id"];

const CONSTRAINT_FIELDS: &[&str] = &[
    "constraint_name",
    "check_expr",
    "constraint_type",
    "rely_flag",
    "enable_flag",
    "validate_flag",
    "name_generated_type",
];

#[derive(Clone, Copy)]
pub enum Relation {
    Constraint,
    ForeignKey,
    Trigger,
}

impl Relation {
    /// Visit visible identities in descending ID order at this statement's snapshot.
    /// Foreign keys belong to both their child and their parent. History rows for
    /// other owners are excluded before selecting an identity's latest revision.
    pub fn visit_live(
        self,
        statement: &ReadStatement<'_>,
        owner: u64,
        version: i64,
        mut visit: impl FnMut(u64) -> Result<()>,
    ) -> Result<()> {
        let owner = i64::try_from(owner).map_err(|_| Error::InvalidData)?;
        let fields: &[&str] = match self {
            Self::Constraint => CONSTRAINT_HISTORY_FIELDS,
            Self::ForeignKey => &[
                "foreign_key_id",
                "schema_version",
                "is_deleted",
                "child_table_id",
                "parent_table_id",
            ],
            Self::Trigger => &[
                "trigger_id",
                "schema_version",
                "is_deleted",
                "base_object_id",
            ],
        };
        self.visit_history(statement, owner, version, fields, |id, _, _| visit(id))
    }

    fn visit_history(
        self,
        statement: &ReadStatement<'_>,
        owner: i64,
        version: i64,
        fields: &[&str],
        mut visit: impl FnMut(u64, i64, ProjectedRow<'_>) -> Result<()>,
    ) -> Result<()> {
        let (table, prefix) = match self {
            Self::Constraint => (CatalogTable::ConstraintHistory, Some(owner)),
            Self::ForeignKey => (CatalogTable::ForeignKeyHistory, None),
            Self::Trigger => (CatalogTable::TriggerHistory, None),
        };
        let mut history = VisibleHistory {
            owner,
            version,
            previous: None,
        };
        statement.scan_descending(table, prefix, fields, |row| {
            let id = row.integer(0)?.ok_or(Error::Unexpected)?;
            let revision = row.integer(1)?.ok_or(Error::Unexpected)?;
            let deleted = row.integer(2)?.ok_or(Error::Unexpected)? != 0;
            let source = row.integer(3)?;
            let target = if matches!(self, Self::ForeignKey) {
                row.integer(4)?
            } else {
                None
            };
            if history.visible(id, revision, deleted, source, target)? {
                visit(id as u64, revision, row)?;
            }
            Ok(())
        })
    }
}

struct VisibleHistory {
    owner: i64,
    version: i64,
    previous: Option<(i64, i64)>,
}

impl VisibleHistory {
    fn visible(
        &mut self,
        id: i64,
        revision: i64,
        deleted: bool,
        source: Option<i64>,
        target: Option<i64>,
    ) -> Result<bool> {
        if revision > self.version || (source != Some(self.owner) && target != Some(self.owner)) {
            return Ok(false);
        }
        if id <= 0 || revision <= 0 || self.previous == Some((id, revision)) {
            return Err(Error::InvalidData);
        }
        let previous = self.previous.replace((id, revision));
        Ok(!deleted && previous.is_none_or(|(prior_id, _)| prior_id != id))
    }
}

pub struct TableRelationName {
    pub relation: Relation,
    pub table: u64,
    pub id: u64,
    pub name: Vec<u8>,
}

/// Read both name lists at one statement snapshot. A failure in either history
/// discards the batch. Foreign keys belong to their child table; each table's
/// entries of a given kind are returned in descending relation ID order.
pub fn table_relation_names(
    statement: &ReadStatement<'_>,
    tables: &[u64],
    version: i64,
) -> Result<Vec<TableRelationName>> {
    let mut names = Vec::new();
    if tables.is_empty() {
        return Ok(names);
    }
    let mut owners = HashMap::new();
    owners
        .try_reserve(tables.len())
        .map_err(|_| Error::OutOfMemory)?;
    for &table in tables {
        let owner = i64::try_from(table).map_err(|_| Error::InvalidArgument)?;
        owners.insert(
            owner,
            VisibleHistory {
                owner,
                version,
                previous: None,
            },
        );
    }
    let constraint_prefix = (owners.len() == 1).then(|| tables[0] as i64);
    let foreign_key_fields: &[&str] = &[
        "foreign_key_id",
        "schema_version",
        "is_deleted",
        "child_table_id",
        "foreign_key_name",
    ];
    let constraint_name_fields = [CONSTRAINT_HISTORY_FIELDS, &CONSTRAINT_FIELDS[..1]].concat();
    for (kind, table, prefix, fields) in [
        (
            Relation::ForeignKey,
            CatalogTable::ForeignKeyHistory,
            None,
            foreign_key_fields,
        ),
        (
            Relation::Constraint,
            CatalogTable::ConstraintHistory,
            constraint_prefix,
            &constraint_name_fields,
        ),
    ] {
        for history in owners.values_mut() {
            history.previous = None;
        }
        statement.scan_descending(table, prefix, fields, |row| {
            let Some(owner) = row.integer(3)? else {
                return Ok(());
            };
            let Some(history) = owners.get_mut(&owner) else {
                return Ok(());
            };
            let revision = row.integer(1)?.ok_or(Error::NullValue)?;
            if revision > version {
                return Ok(());
            }
            let id = row.integer(0)?.ok_or(Error::NullValue)?;
            let deleted = row.integer(2)?.ok_or(Error::NullValue)? != 0;
            // Every selected FK revision carries its name, including tombstones.
            // A deleted constraint has no name. Older live revisions still have
            // to decode, even when a newer revision hides them.
            let name = if deleted && matches!(kind, Relation::Constraint) {
                &[][..]
            } else {
                row.bytes(4)?.ok_or(Error::NullValue)?
            };
            if history.visible(id, revision, deleted, Some(owner), None)? {
                names.try_reserve(1).map_err(|_| Error::OutOfMemory)?;
                names.push(TableRelationName {
                    relation: kind,
                    table: owner as u64,
                    id: id as u64,
                    name: copy_text(name)?,
                });
            }
            Ok(())
        })?;
    }
    Ok(names)
}

/// A committed constraint definition and its column identities, in catalog order.
pub struct Constraint {
    pub id: u64,
    pub version: i64,
    pub name: Vec<u8>,
    pub expression: Vec<u8>,
    pub kind: i64,
    pub rely: bool,
    pub enabled: bool,
    pub validation: i64,
    pub name_origin: i64,
    pub columns: Vec<u64>,
}

pub struct ForeignKey {
    pub id: u64,
    pub child: u64,
    pub parent: u64,
    pub name: Vec<u8>,
    pub update_action: i64,
    pub delete_action: i64,
    pub rely: bool,
    pub enabled: bool,
    pub validation: i64,
    pub reference_kind: i64,
    pub reference_id: u64,
    pub mock_parent: bool,
    pub name_origin: i64,
    pub columns: Vec<ForeignKeyColumn>,
}

pub struct ForeignKeyColumn {
    pub child: u64,
    pub parent: u64,
}

/// Read inbound and outbound keys in descending identity order. Column
/// identities belong to the selected key and are read on the same snapshot.
pub fn foreign_keys(
    statement: &ReadStatement<'_>,
    owner: u64,
    version: i64,
) -> Result<Vec<ForeignKey>> {
    const FIELDS: &[&str] = &[
        "foreign_key_id",
        "schema_version",
        "is_deleted",
        "child_table_id",
        "parent_table_id",
        "update_action",
        "delete_action",
        "foreign_key_name",
        "rely_flag",
        "enable_flag",
        "validate_flag",
        "ref_cst_type",
        "ref_cst_id",
        "is_parent_table_mock",
        "name_generated_type",
    ];
    let owner = i64::try_from(owner).map_err(|_| Error::InvalidArgument)?;
    let mut history = VisibleHistory {
        owner,
        version,
        previous: None,
    };
    let mut keys = Vec::new();
    statement.scan_descending(CatalogTable::ForeignKeyHistory, None, FIELDS, |row| {
        let child = row.integer(3)?;
        let parent = row.integer(4)?;
        if child != Some(owner) && parent != Some(owner) {
            return Ok(());
        }
        let revision = row.integer(1)?.ok_or(Error::NullValue)?;
        if revision > version {
            return Ok(());
        }
        let id = row.integer(0)?.ok_or(Error::NullValue)?;
        let deleted = row.integer(2)?.ok_or(Error::NullValue)? != 0;
        let selected = history.visible(id, revision, deleted, child, parent)?;
        if !deleted {
            let key = ForeignKey {
                id: id as u64,
                child: child.ok_or(Error::NullValue)? as u64,
                parent: parent.ok_or(Error::NullValue)? as u64,
                name: copy_text(row.bytes(7)?.ok_or(Error::NullValue)?)?,
                update_action: row.integer(5)?.ok_or(Error::NullValue)?,
                delete_action: row.integer(6)?.ok_or(Error::NullValue)?,
                rely: row.integer(8)?.unwrap_or(0) != 0,
                enabled: row.integer(9)?.unwrap_or(1) != 0,
                validation: row.integer(10)?.unwrap_or(1),
                reference_kind: row.integer(11)?.unwrap_or(0),
                reference_id: row.integer(12)?.map_or(u64::MAX, |value| value as u64),
                mock_parent: row.integer(13)?.unwrap_or(0) != 0,
                name_origin: row.integer(14)?.unwrap_or(0),
                columns: Vec::new(),
            };
            if selected {
                keys.try_reserve(1).map_err(|_| Error::OutOfMemory)?;
                keys.push(key);
            }
        }
        Ok(())
    })?;
    for key in &mut keys {
        key.columns = foreign_key_columns(statement, key.id as i64, version)?;
    }
    Ok(keys)
}

fn foreign_key_columns(
    statement: &ReadStatement<'_>,
    key: i64,
    cutoff: i64,
) -> Result<Vec<ForeignKeyColumn>> {
    use std::cmp::Reverse;

    let mut revisions = Vec::new();
    statement.scan_integer_prefix(
        CatalogTable::ForeignKeyColumnHistory,
        key,
        &[
            "position",
            "schema_version",
            "is_deleted",
            "child_column_id",
            "parent_column_id",
        ],
        |row| {
            let version = row.integer(1)?.ok_or(Error::NullValue)?;
            if version <= cutoff {
                revisions.try_reserve(1).map_err(|_| Error::OutOfMemory)?;
                revisions.push((
                    (row.integer(0)?, Reverse(version)),
                    row.integer(2)?.ok_or(Error::NullValue)? != 0,
                    (
                        row.integer(3)?.ok_or(Error::NullValue)? as u64,
                        row.integer(4)?.ok_or(Error::NullValue)? as u64,
                    ),
                ));
            }
            Ok(())
        },
    )?;
    revisions.sort_by_key(|revision| revision.0);
    let mut columns = Vec::new();
    let mut previous = Some((0, 0));
    for (_, deleted, pair) in revisions {
        if previous.replace(pair) != Some(pair) && !deleted {
            columns.try_reserve(1).map_err(|_| Error::OutOfMemory)?;
            columns.push(ForeignKeyColumn {
                child: pair.0,
                parent: pair.1,
            });
        }
    }
    Ok(columns)
}

/// Read both histories using the caller's storage snapshot and catalog cutoff.
pub fn constraints(
    statement: &ReadStatement<'_>,
    owner: u64,
    version: i64,
) -> Result<Vec<Constraint>> {
    read_constraints(statement, owner, version, false)
}

pub(crate) fn batch_constraints(
    statement: &ReadStatement<'_>,
    owner: u64,
    version: i64,
) -> Result<Vec<Constraint>> {
    read_constraints(statement, owner, version, version == i64::MAX)
}

fn read_constraints(
    statement: &ReadStatement<'_>,
    owner: u64,
    version: i64,
    current: bool,
) -> Result<Vec<Constraint>> {
    let owner = i64::try_from(owner).map_err(|_| Error::InvalidArgument)?;
    let mut result = Vec::new();
    let mut collect = |id, revision, row: ProjectedRow<'_>, offset| {
        let kind = row.integer(offset + 2)?.unwrap_or(0);
        let validation = row.integer(offset + 5)?.unwrap_or(1);
        let name_origin = row.integer(offset + 6)?.unwrap_or(0);
        // Persisted kinds run from unspecified through NOT NULL. Validation
        // and name origin are three-state codes in the schema catalog.
        if !(0..=4).contains(&kind)
            || !(0..=2).contains(&validation)
            || !(0..=2).contains(&name_origin)
        {
            return Err(Error::InvalidData);
        }
        result.try_reserve(1).map_err(|_| Error::OutOfMemory)?;
        result.push(Constraint {
            id,
            version: revision,
            name: copy_text(row.bytes(offset)?.ok_or(Error::NullValue)?)?,
            expression: copy_text(row.bytes(offset + 1)?.ok_or(Error::NullValue)?)?,
            kind,
            rely: row.integer(offset + 3)?.unwrap_or(0) != 0,
            enabled: row.integer(offset + 4)?.unwrap_or(1) != 0,
            validation,
            name_origin,
            columns: Vec::new(),
        });
        Ok(())
    };
    if current {
        let key = &CONSTRAINT_HISTORY_FIELDS[..2];
        let fields = [key, CONSTRAINT_FIELDS].concat();
        statement.scan_descending(
            CatalogTable::ConstraintDefinitions,
            Some(owner),
            &fields,
            |row| {
                let id = row.integer(0)?.ok_or(Error::Unexpected)?;
                let revision = row.integer(1)?.ok_or(Error::Unexpected)?;
                if id <= 0 || revision <= 0 {
                    return Err(Error::InvalidData);
                }
                collect(id as u64, revision, row, key.len())
            },
        )?;
    } else {
        let fields = [CONSTRAINT_HISTORY_FIELDS, CONSTRAINT_FIELDS].concat();
        Relation::Constraint.visit_history(
            statement,
            owner,
            version,
            &fields,
            |id, revision, row| collect(id, revision, row, CONSTRAINT_HISTORY_FIELDS.len()),
        )?;
    }
    if result.is_empty() {
        return Ok(result);
    }
    // Both scans descend by constraint ID. Advance through visible definitions
    // once, skipping columns of constraints already dropped at the cutoff.
    let mut definitions = result.iter_mut().peekable();
    let mut previous = None;
    statement.scan_descending(
        CatalogTable::ConstraintColumnHistory,
        Some(owner),
        &["constraint_id", "column_id", "schema_version", "is_deleted"],
        |row| {
            let revision = row.integer(2)?.ok_or(Error::Unexpected)?;
            if revision > version {
                return Ok(());
            }
            let id = row.integer(0)?.ok_or(Error::Unexpected)?;
            let column = row.integer(1)?.ok_or(Error::Unexpected)?;
            if id <= 0 || column <= 0 || revision <= 0 {
                return Err(Error::InvalidData);
            }
            let key = (id, column);
            if previous.replace(key) == Some(key) || row.integer(3)?.ok_or(Error::Unexpected)? != 0
            {
                return Ok(());
            }
            let id = id as u64;
            while definitions.peek().is_some_and(|row| row.id > id) {
                definitions.next();
            }
            if let Some(def) = definitions.peek_mut().filter(|row| row.id == id) {
                def.columns.try_reserve(1).map_err(|_| Error::OutOfMemory)?;
                def.columns.push(column as u64);
            }
            Ok(())
        },
    )?;
    result.reverse();
    for def in &mut result {
        def.columns.reverse();
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owner_and_cutoff_are_applied_before_tombstones() {
        let mut rows = VisibleHistory {
            owner: 10,
            version: 50,
            previous: None,
        };
        let mut visible = Vec::new();
        for (id, revision, deleted, source, target) in [
            (5, 60, true, Some(10), None),
            (5, 45, true, Some(20), None),
            (5, 40, false, Some(10), None),
            (4, 35, true, None, Some(10)),
            (4, 20, false, Some(10), Some(10)),
            (3, 30, false, None, Some(10)),
            (3, 10, false, None, Some(10)),
            (2, 25, false, None, None),
        ] {
            if rows.visible(id, revision, deleted, source, target).unwrap() {
                visible.push(id);
            }
        }
        assert_eq!(visible, [5, 3]);
    }

    #[test]
    fn contradictory_physical_revisions_reject_publication() {
        let mut rows = VisibleHistory {
            owner: 10,
            version: 20,
            previous: None,
        };
        assert!(rows.visible(3, 20, false, Some(10), None).unwrap());
        assert_eq!(
            rows.visible(3, 20, true, None, Some(10)),
            Err(Error::InvalidData)
        );
    }
}
