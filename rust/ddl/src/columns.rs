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

use super::Ddl;
use catalog::{CatalogEdit, TableChange, TableName};
use catalog_types::{change::NotNullName, native_table::VersionedColumns};

pub enum NotNullCheck {
    Existing(u64),
    AddedWithoutDefault,
}

impl Ddl<'_> {
    /// Validate the latest rows after taking AccessExclusive. Keep that
    /// lock through publication so a concurrent insert cannot invalidate the scan.
    pub fn set_not_null(
        &self,
        name: TableName<'_>,
        expected: catalog::RelationVersion,
        schema: &VersionedColumns,
        check: NotNullCheck,
        names: &[NotNullName],
    ) -> error::Result<()> {
        self.execute(|catalog| {
            let edit = catalog.table(name)?;
            edit.require_identity(expected)?;
            let table = edit.table().clone().into_descriptor()?;
            let snapshot = self.storage.catalog_snapshot(self.tx)?;
            let read = self
                .storage
                .read(table.leaf().base.tablet, &snapshot, None)?;
            match check {
                NotNullCheck::Existing(column) => row_store::require_non_null(table.codec(), &read, column)?,
                NotNullCheck::AddedWithoutDefault => {
                    if row_store::scan(table.codec(), &read, None, None)?.advance()?.is_some() {
                        return Err(row_store::Error::NotNullViolation.into());
                    }
                }
            }
            self.apply_revision(catalog, edit, schema, None, names)
        })
    }

    pub fn revise_table<'n>(
        &self,
        name: impl Into<TableName<'n>>,
        expected: catalog::RelationVersion,
        schema: &VersionedColumns,
        behavior: Option<super::DropBehavior>,
        names: &[NotNullName],
    ) -> error::Result<()> {
        self.execute(|catalog| {
            let name = name.into();
            let edit = catalog.table(name)?;
            edit.require_identity(expected)?;
            self.apply_revision(catalog, edit, schema, behavior, names)
        })
    }

    pub(super) fn apply_revision(
        &self,
        catalog: CatalogEdit<'_>,
        mut edit: catalog::TableEdit,
        schema: &VersionedColumns,
        behavior: Option<super::DropBehavior>,
        names: &[NotNullName],
    ) -> error::Result<()> {
        let roots = catalog.revision_deletions(&edit, schema)?;
        self.delete_objects(
            &catalog,
            &roots,
            behavior.unwrap_or(super::DropBehavior::Restrict),
            std::slice::from_mut(&mut edit),
        )?;
        edit.revise(schema)?;
        let table = edit.table();
        self.storage
            .stage_tablet_write_revision(self.tx, table.tablet, table.revision)?;
        self.stage_layout(table.tablet, schema)?;
        catalog
            .stage_table(edit, TableChange::Columns { not_null: names })
            .map_err(error::Error::from)
    }
}
