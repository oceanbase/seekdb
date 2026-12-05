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

use crate::{CatalogTable, Error, ProjectedRow, ReadStatement, Result};

const CONSTRAINT_FIELDS: &[&str] = &[
    "constraint_id",
    "schema_version",
    "is_deleted",
    "table_id",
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
            Self::Constraint => &CONSTRAINT_FIELDS[..4],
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

fn required_text(bytes: Option<&[u8]>) -> Result<Vec<u8>> {
    let bytes = bytes.ok_or(Error::NullValue)?;
    let mut owned = Vec::new();
    owned
        .try_reserve_exact(bytes.len())
        .map_err(|_| Error::OutOfMemory)?;
    owned.extend_from_slice(bytes);
    Ok(owned)
}

/// Read both histories using the caller's storage snapshot and catalog cutoff.
pub fn constraints(
    statement: &ReadStatement<'_>,
    owner: u64,
    version: i64,
) -> Result<Vec<Constraint>> {
    let owner = i64::try_from(owner).map_err(|_| Error::InvalidArgument)?;
    let mut result = Vec::new();
    Relation::Constraint.visit_history(
        statement,
        owner,
        version,
        CONSTRAINT_FIELDS,
        |id, revision, row| {
            let kind = row.integer(6)?.unwrap_or(0);
            let validation = row.integer(9)?.unwrap_or(1);
            let name_origin = row.integer(10)?.unwrap_or(0);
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
                name: required_text(row.bytes(4)?)?,
                expression: required_text(row.bytes(5)?)?,
                kind,
                rely: row.integer(7)?.unwrap_or(0) != 0,
                enabled: row.integer(8)?.unwrap_or(1) != 0,
                validation,
                name_origin,
                columns: Vec::new(),
            });
            Ok(())
        },
    )?;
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
