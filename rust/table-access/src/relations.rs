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

use crate::{CatalogTable, Error, ReadStatement, Result};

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
        let (table, prefix, fields): (_, _, &[&str]) = match self {
            Self::Constraint => (
                CatalogTable::ConstraintHistory,
                Some(owner),
                &["constraint_id", "schema_version", "is_deleted", "table_id"],
            ),
            Self::ForeignKey => (
                CatalogTable::ForeignKeyHistory,
                None,
                &[
                    "foreign_key_id",
                    "schema_version",
                    "is_deleted",
                    "child_table_id",
                    "parent_table_id",
                ],
            ),
            Self::Trigger => (
                CatalogTable::TriggerHistory,
                None,
                &[
                    "trigger_id",
                    "schema_version",
                    "is_deleted",
                    "base_object_id",
                ],
            ),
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
                visit(id as u64)?;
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
