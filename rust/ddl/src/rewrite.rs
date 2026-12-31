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

use crate::{table::layout::StorageAction, Ddl};
use catalog::{CatalogEdit, Check, Relation, TableEdit};
use catalog_types::native_table::VersionedColumns;

/// Work that survives catalog staging. Keep the two layouts, not the
/// catalog snapshot or any row data. Old tablets are needed until the
/// last row has been copied successfully.
pub(super) struct RowWork<'a> {
    pub source: Relation,
    pub target: Relation,
    pub schema: VersionedColumns,
    pub checks: Vec<Check>,
    pub transforms: std::collections::BTreeMap<u64, row_store::RowTransform<'a>>,
    pub generated: Vec<(usize, row_store::RowExpression)>,
    pub identities: Vec<(u64, catalog::SequenceCounter)>,
    pub action: StorageAction,
    pub retired: Vec<storage_row::TabletId>,
}

impl<S: catalog_storage::SchemaChange> Ddl<'_, S> {
    pub(super) fn stage_altered_layout(
        &self,
        catalog: &CatalogEdit<'_>,
        edit: &mut TableEdit,
        schema: &VersionedColumns,
        action: StorageAction,
    ) -> error::Result<Vec<storage_row::TabletId>> {
        let mut old = Vec::new();
        if action == StorageAction::Rewrite {
            old.extend(edit.table().tablets());
            // The copy still needs ADD defaults for new columns, but every
            // tuple in the replacement storage will have its values materialized.
            let mut materialized = schema.clone();
            for column in &mut materialized.columns {
                column.definition.storage.has_original_default = false;
                column.definition.storage.original_default.clear();
            }
            let new = self.stage_table_roots(catalog, &materialized, edit.table().indexes.len())?;
            edit.rewrite(&new, &materialized)?;
        } else {
            let changed = schema.generation != edit.table().schema().generation;
            if changed {
                edit.revise(schema)?;
            } else {
                edit.advance_revision()?;
            }
            let table = edit.table();
            self.storage
                .stage_revision(table.tablet, table.revision)?;
            if changed {
                self.stage_layout(table.tablet, schema)?;
            }
        }
        Ok(old)
    }

    pub(super) fn apply_rows(&self, work: RowWork<'_>) -> error::Result<()> {
        self.copy_rows(work, false)
    }

    pub(super) fn copy_rows(&self, work: RowWork<'_>, preserve_locator: bool) -> error::Result<()> {
        let RowWork {
            source, target, schema, checks, transforms, generated, identities, action, retired,
        } = work;
        let read = self
            .storage
            .read(source.leaf()?.base.tablet)?;
        let leaf = target.leaf()?;
        let visit = |statement: Option<&dyn storage_row::StatementWrite>| {
            let writer = statement.map(|statement| {
                let mut writer = row_store::RowWriter::new(statement);
                if let Some(calls) = &self.calls {
                    writer = writer.with_calls(Box::new(calls));
                }
                if preserve_locator {
                    writer.preserving_locator()
                } else {
                    writer
                }
            });
            let mut deferred = target.indexes().iter()
                .filter(|i| i.timing != catalog::ConstraintTiming::Immediate)
                .map(|i| Ok((target.index_target(i.oid)?, std::collections::BTreeSet::new())))
                .collect::<error::Result<Vec<_>>>()?;
            row_store::visit_altered_rows(source.codec(),
                &read,
                target.codec(),
                &schema,
                &transforms,
                &generated,
                &identities,
                |sequence| Ok(sequence.next(&self.storage)?),
                |row| {
                    for check in &checks {
                        check.validate_existing(&target, row, self.notice)?;
                    }
                    for (index, keys) in &mut deferred {
                        if index.constraint_key(target.codec(), row, self.row_context())?
                            .is_some_and(|key| !keys.insert(key))
                        {
                            return Err(crate::index::backfill::index_build_error(&target,
                                row_store::Error::DuplicateKey { tablet: index.tablet }, row));
                        }
                    }
                    match (&writer, action) {
                        (Some(writer), StorageAction::Rewrite) => {
                            writer.insert_rewritten_with_notice(leaf, row, self.notice)
                                .map_err(|error| crate::index::backfill::index_build_error(&target, error, row))?;
                            storage_row::catalog_step("rewrite");
                        }
                        (Some(writer), StorageAction::Backfill { first }) => {
                            writer.backfill_indexes(leaf, first, row)
                                .map_err(|error| crate::index::backfill::index_build_error(&target, error, row))?;
                            storage_row::catalog_step("backfill");
                        }
                        (None, StorageAction::Validate) => storage_row::catalog_step("validate"),
                        _ => return Err(catalog::Error::InvalidCatalog.into()),
                    }
                    Ok(())
                },
            ).map_err(|error| {
                let Some(row_store::Error::NotNull { slot }) = error.downcast_ref() else {
                    return error;
                };
                target.existing_null(*slot).into()
            })
        };
        if action == StorageAction::Validate {
            visit(None)?;
        } else {
            self.storage.with_statement(|statement| visit(Some(statement)))?;
        }
        if !retired.is_empty() {
            self.retire(&retired)?;
        }
        Ok(())
    }
}
