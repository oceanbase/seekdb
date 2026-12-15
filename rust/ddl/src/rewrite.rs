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
use catalog::ConstraintTarget;
use catalog::{CatalogEdit, TableChange, TableName};
use catalog_types::native_table::VersionedColumns;

pub enum Rewrite<'a> {
    Columns,
    DropColumn(DropBehavior),
    Primary {
        name: Option<&'a str>,
        drop: Option<(&'a [u8], DropBehavior)>,
    },
}

impl Ddl<'_> {
    /// Re-encode rows into new roots, rebuilding all secondary indexes.
    /// The caller has validated that existing values fit the new types.
    pub fn rewrite_table(
        &self,
        name: TableName<'_>,
        expected: &catalog::Table,
        schema: &VersionedColumns,
        change: Rewrite<'_>,
    ) -> error::Result<()> {
        self.execute(|catalog| {
            let mut edit = catalog.table(name)?;
            edit.require_identity(expected.version())?;
            let primary = match change {
                Rewrite::Columns => None,
                Rewrite::DropColumn(behavior) => {
                    let roots = catalog.revision_deletions(&edit, schema)?;
                    self.delete_objects(
                        &catalog,
                        &roots,
                        behavior,
                        std::slice::from_mut(&mut edit),
                    )?;
                    return self.rewrite(catalog, edit, schema, None);
                }
                Rewrite::Primary { name, drop: None } => name,
                Rewrite::Primary {
                    name: primary,
                    drop: Some((drop, behavior)),
                } => {
                    // The old descriptor still reads the clustered source. Remove
                    // the constraint first so its name can be reused in this command.
                    match catalog.constraint_target(&edit, drop)? {
                        ConstraintTarget::Primary(address) => self.delete_objects(
                            &catalog,
                            &[address],
                            behavior,
                            std::slice::from_mut(&mut edit),
                        )?,
                        ConstraintTarget::Unique(address) => {
                            if edit.table().schema().primary_key().is_some() {
                                return Err(catalog::Error::MultiplePrimaryKeys.into());
                            }
                            self.remove_indexes(catalog, vec![edit], &[address], behavior)?;
                        }
                        ConstraintTarget::NotNull(_) => {
                            return Err(catalog::Error::UnsupportedConstraint.into())
                        }
                    }
                    return self.with_catalog(|catalog| {
                        let edit = catalog.table(name)?;
                        self.rewrite(catalog, edit, schema, primary)
                    });
                }
            };
            self.rewrite(catalog, edit, schema, primary)
        })
    }

    pub(super) fn rewrite(
        &self,
        catalog: CatalogEdit<'_>,
        mut edit: catalog::TableEdit,
        schema: &VersionedColumns,
        primary_name: Option<&str>,
    ) -> error::Result<()> {
        let old = edit.table().tablets().collect::<Vec<_>>();
        let snapshot = self.storage.catalog_snapshot(self.tx)?;
        let source = edit.table().clone().into_descriptor()?;
        let read = self
            .storage
            .read(source.leaf().base.tablet, &snapshot, None)?;
        let new = self.stage_table_roots(&catalog, schema, edit.table().indexes.len())?;
        edit.rewrite(&new, schema)?;
        let dest = edit.table().clone().into_descriptor()?;
        self.with_statement(|statement| {
            let rows = row_store::RowWriter {
                engine: self.storage,
                tx: self.tx,
                statement,
            };
            Ok(rows.rewrite_rows(source.codec(), &read, dest.leaf())?)
        })?;
        self.retire(&old)?;
        catalog.stage_table(edit, TableChange::Rewrite { primary_name })?;
        Ok(())
    }
}
