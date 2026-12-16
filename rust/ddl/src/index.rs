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

use super::{Ddl, DropBehavior};
use catalog::{CatalogEdit, Index, RelationVersion, TableChange, TableName};
use catalog::{ObjectAddress, TableEdit};
use catalog_storage::NewIndex;
use std::collections::BTreeSet;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum IndexKind {
    Ordinary,
    Unique,
    UniqueConstraint { generated: bool },
}

impl<S: catalog_storage::SchemaChange> Ddl<S> {
    pub fn drop_indexes(
        &self,
        mut names: Vec<TableName<'_>>,
        if_exists: bool,
        behavior: DropBehavior,
    ) -> error::Result<()> {
        names.sort_unstable_by_key(|n| (n.schema, n.table));
        names.dedup_by_key(|n| (n.schema, n.table));
        self.execute(|catalog| {
            let mut owners = BTreeSet::new();
            let mut roots = Vec::new();
            for name in names {
                let (owner, address) = match catalog.index_owner(name) {
                    Err(catalog::Error::IndexNotFound | catalog::Error::SchemaNotFound)
                        if if_exists =>
                    {
                        continue
                    }
                    result => result?,
                };
                owners.insert((name.schema, owner));
                roots.push(address);
            }
            let mut edits = Vec::new();
            for (schema, table) in owners {
                edits.push(catalog.table(TableName {
                    schema,
                    table: &table,
                })?);
            }
            self.remove_indexes(catalog, edits, &roots, behavior)
        })
    }

    pub fn create_index(
        &self,
        name: TableName<'_>,
        expected: RelationVersion,
        codec: &row_store::RowCodec,
        index_name: &[u8],
        column_name: &[u8],
        kind: IndexKind,
    ) -> error::Result<()> {
        let column = codec.index_column(column_name)?;
        let unique = kind != IndexKind::Ordinary;
        self.create_index_with(
            name,
            expected,
            index_name,
            column,
            kind,
            |primary, row| Ok(codec.backfill_key(column, unique, primary, row)?),
        )
    }

    /// Execute a projection against the locked source revision.
    pub fn create_index_with<'n>(
        &self,
        name: impl Into<TableName<'n>>,
        expected: RelationVersion,
        index_name: &[u8],
        column: u64,
        kind: IndexKind,
        mut project: impl FnMut(&[u8], &[u8]) -> error::Result<Option<Vec<u8>>>,
    ) -> error::Result<()> {
        self.execute(|catalog| {
            let name = name.into();
            let unique = kind != IndexKind::Ordinary;
            let constraint = matches!(kind, IndexKind::UniqueConstraint { .. });
            let mut edit = if constraint {
                catalog.table(name)?
            } else {
                catalog.lock_table(name, catalog_storage::ObjectLockMode::Share)?
            };
            edit.require_identity(expected)?;
            // Resolve namespace collisions before allocating a root or
            // checking data uniqueness. The catalog key arbitrates concurrent DDL.
            let generated = matches!(kind, IndexKind::UniqueConstraint { generated: true });
            let (oid, index_name) =
                catalog.allocate_index(&edit, index_name, constraint, generated)?;
            let tablet = catalog.new_tablets(1)?[0];
            let target = self.storage.stage_index(tablet)?;
            let index = Index {
                oid,
                encoding: row_store::IndexEncoding::Signed,
                tablet,
                column,
                name: index_name,
                unique,
            };
            edit.add_index(index)?;
            let table = edit.table();
            target.backfill(table.tablet, table.revision, unique, &mut project)?;
            catalog
                .stage_table(edit, TableChange::Index { constraint })
                .map_err(error::Error::from)
        })
    }

    pub fn drop_index<'n>(
        &self,
        name: impl Into<TableName<'n>>,
        index: &[u8],
    ) -> error::Result<()> {
        self.execute(|catalog| {
            let name = name.into();
            let index = std::str::from_utf8(index).map_err(|_| catalog::Error::IndexNotFound)?;
            let (owner, address) = catalog.index_owner(TableName {
                table: index,
                ..name
            })?;
            if owner != name.table {
                return Err(catalog::Error::IndexNotFound.into());
            }
            let edit = catalog.table(name)?;
            self.remove_indexes(catalog, vec![edit], &[address], DropBehavior::Restrict)
        })
    }

    pub(super) fn remove_indexes(
        &self,
        catalog: CatalogEdit<'_>,
        mut edits: Vec<TableEdit>,
        roots: &[ObjectAddress],
        behavior: DropBehavior,
    ) -> error::Result<()> {
        self.delete_objects(&catalog, roots, behavior, &mut edits)?;
        for edit in &mut edits {
            edit.advance_revision()?;
            let table = edit.table();
            self.storage
                .stage_revision(table.tablet, table.revision)?;
        }
        for edit in edits {
            catalog.stage_table(edit, TableChange::Storage)?;
        }
        Ok(())
    }
}
