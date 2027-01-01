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

use crate::{Ddl, DropBehavior};
use super::IndexKind;
use catalog::{CatalogEdit, Index, RelationVersion, TableChange, TableName};
use catalog::{ObjectAddress, TableEdit};
use catalog_storage::IndexSource;
use std::collections::BTreeSet;

/// The definition and its write revision committed together. Recheck
/// their identity under the table lock before touching the registered root.
pub struct IndexBuild {
    id: catalog::Oid,
    owner: RelationVersion,
}

impl IndexBuild {
    pub fn finish(self, ddl: &Ddl<'_, impl catalog_storage::SchemaChange>) -> error::Result<()> {
        ddl.execute(|catalog| {
            let mut edit = catalog.lock_index_table(self.id)?;
            edit.require_identity(self.owner)?;
            edit.advance_index_revision()?;
            let table = edit.table();
            let definition = table.indexes.iter().find(|index| index.oid == self.id && !index.valid)
                .ok_or(catalog::Error::IndexNotFound)?;
            let relation = table.clone().into_descriptor()?.in_schema(&edit.namespace);
            let index = relation.index_target(self.id)?;
            let input = IndexSource {
                tablet: table.tablet,
                revision: table.revision,
                online: Some(catalog_storage::OnlineIndex {
                    lock: catalog.index_build_lock(table.oid)?,
                    validate_expression: definition.predicate.is_some()
                        || definition.parts.iter().any(|part| matches!(part, catalog::IndexPart::Expression(..))),
                }),
            };
            let target = ddl.storage.registered_index(index.tablet)?;
            ddl.backfill_index(target, input, index.unique, index.unique.then_some(table), None,
                &mut checked_projection(&relation, index, ddl.notice))?;
            ddl.storage.stage_index_revision(table.tablet, table.revision)?;
            catalog.publish_rebuilt_index(self.id)?;
            catalog.stage_table(edit, TableChange::Storage)?;
            Ok(())
        })
    }
}

impl<S: catalog_storage::SchemaChange> Ddl<'_, S> {
    pub(crate) fn rebuild_record_indexes(&self, indexes: catalog::RecordIndexes) -> error::Result<()> {
        if indexes.is_empty() {
            return Ok(());
        }
        self.with_catalog(|catalog| {
            for (edit, ids) in indexes.stage(&catalog)? {
                self.rebuild_secondary_indexes(&catalog, edit, &ids)?;
            }
            Ok(())
        })
    }

    fn rebuild_secondary_indexes(
        &self,
        catalog: &CatalogEdit<'_>,
        mut edit: TableEdit,
        ids: &[catalog::Oid],
    ) -> error::Result<()> {
        let roots = catalog.new_tablets(ids.len())?;
        let retired = edit.replace_index_roots(ids, &roots)?;
        let table = edit.table();
        let source = table.clone().into_descriptor()?.in_schema(&edit.namespace);
        for &id in ids {
            let index = source.index_target(id)?;
            let target = self.storage.stage_index(index.tablet)?;
            let exclusion = gist_exclusion(&source, index)?;
            let mut project = checked_projection(&source, index, self.notice);
            let input = IndexSource {
                tablet: table.tablet,
                revision: table.revision,
                online: None,
            };
            self.backfill_index(target, input, index.unique, index.unique.then_some(table), exclusion, &mut project)?;
            catalog.publish_rebuilt_index(id)?;
        }
        catalog.stage_table(edit, TableChange::Storage)?;
        self.retire(&retired)
    }

    pub(crate) fn reindex(&self, name: TableName<'_>) -> error::Result<()> {
        self.execute(|catalog| {
            for (edit, id) in catalog.lock_reindex(name)? {
                if edit.table().clustered_index() == Some(id) {
                    self.rebuild_clustered_index(&catalog, edit, name.table)?;
                } else {
                    self.rebuild_secondary_indexes(&catalog, edit, &[id])?;
                }
            }
            Ok(())
        })
    }

    /// Build the row store like any other index, with the complete row as
    /// its payload. The old root stays published until this transaction commits.
    fn rebuild_clustered_index(
        &self, catalog: &CatalogEdit<'_>, mut edit: TableEdit, name: &str,
    ) -> error::Result<()> {
        // Open cursors and queued events locate rows through the old root.
        self.check_relation_use(edit.table().oid, name, "REINDEX INDEX")?;
        let source = edit.table().clone().into_descriptor()?;
        let codec = source.codec();
        let [root] = catalog.new_tablets(1)?[..] else { return Err(catalog::Error::InvalidCatalog.into()) };
        let retired = edit.replace_clustered_root(root)?;
        let table = edit.table();
        let target = self.storage.stage_index(root)?;
        self.stage_layout(root, table.schema())?;
        let input = IndexSource { tablet: retired, revision: table.revision, online: None };
        self.backfill_index(target, input, true, Some(table), None, &mut |primary, bytes| {
            // Derive the key from the row again. Secondary entries refer to
            // the stored key, so a different one means the row is corrupt.
            let row = codec.decode(primary, bytes, None)?;
            let key = row_store::row_key(codec, row.values())?;
            if key.as_ref() != primary {
                return Err(row_store::Error::InvalidRow.into());
            }
            // Keep the image, including its writer and schema generation.
            let row = storage_row::IndexRow { key: primary.to_vec(), value: Some(bytes.to_vec()) };
            Ok(std::iter::once(row).collect())
        })?;
        catalog.stage_table(edit, TableChange::Storage)?;
        self.retire(&[retired])
    }

    pub(crate) fn choose_index_name(&self, name: TableName<'_>, fields: &[&str], exclusion: bool) -> error::Result<String> {
        self.with_catalog(|catalog| Ok(catalog.choose_index_name(name, fields, exclusion)?))
    }

    pub(crate) fn attach_index(&self, parent: TableName<'_>, child: TableName<'_>) -> error::Result<()> {
        self.execute(|edit| Ok(edit.attach_index(parent, child)?))
    }

    pub(crate) fn create_index_tree(
        &self, name: TableName<'_>, expected: RelationVersion, index: &[u8], access: catalog::IndexAccess, only: bool, unique: bool, nulls_not_distinct: bool,
        parts: Vec<catalog::IndexPart>, predicate: Option<Box<query::Expr>>,
    ) -> error::Result<()> {
        self.execute(|catalog| {
            self.check_relation_use(expected.oid, name.table, "CREATE INDEX")?;
            let builds = catalog.create_index_tree(name, expected, index, access, only, unique, nulls_not_distinct, parts, predicate)?;
            self.populate_indexes(builds)
        })
    }

    pub(crate) fn stage_partition_keys(
        &self,
        name: TableName<'_>,
        keys: &[catalog::InlineIndex],
    ) -> error::Result<Vec<catalog::IndexBuild>> {
        let mut builds = Vec::new();
        for key in keys {
            builds.extend(self.with_catalog(|catalog| Ok(catalog.create_key_tree(name, key)?))?);
        }
        Ok(builds)
    }

    pub(crate) fn inherit_indexes(&self, name: TableName<'_>) -> error::Result<()> {
        self.with_catalog(|catalog| self.populate_indexes(catalog.inherit_indexes(name)?))?;
        // The referenced partition's unique index must be attached before
        // its foreign key action triggers can link to that index.
        self.with_catalog(|catalog| Ok(catalog.inherit_foreign_keys(name)?))
    }

    pub(crate) fn populate_indexes(&self, builds: Vec<catalog::IndexBuild>) -> error::Result<()> {
        for catalog::IndexBuild { relation, indexes } in builds {
            let revision = relation.version().revision;
            let source = relation.leaf()?.base.tablet;
            for oid in indexes {
                let index = relation.index_target(oid)?;
                let target = self.storage.stage_index(index.tablet)?;
                self.backfill_index(target, IndexSource {
                    tablet: source, revision, online: None,
                }, index.unique, None, gist_exclusion(&relation, index)?,
                    &mut checked_projection(&relation, index, self.notice))?;
            }
        }
        Ok(())
    }

    pub(crate) fn create_index(
        &self,
        name: TableName<'_>,
        expected: RelationVersion,
        codec: &row_store::RowCodec,
        index_name: &[u8],
        column: u64,
        kind: IndexKind,
        concurrently: bool,
    ) -> error::Result<Option<IndexBuild>> {
        let unique = kind != IndexKind::Ordinary;
        let (encoding, parts) = codec.column_key(column)?;
        let target = row_store::IndexTarget {
            tablet: storage_row::TabletId(0),
            encoding, parts, column, unique, predicate: None,
            nulls_not_distinct: kind == IndexKind::UniqueNullsNotDistinct,
        };
        self.create_projected_index(
            name, expected, index_name, kind, concurrently, catalog::IndexAccess::Btree,
            Vec::new(), None, &target, codec,
        )
    }

    pub(crate) fn create_projected_index(
        &self,
        name: TableName<'_>,
        expected: RelationVersion,
        index_name: &[u8],
        kind: IndexKind,
        concurrently: bool,
        access: catalog::IndexAccess,
        parts: Vec<catalog::IndexPart>,
        predicate: Option<Box<query::Expr>>,
        target: &row_store::IndexTarget,
        codec: &row_store::RowCodec,
    ) -> error::Result<Option<IndexBuild>> {
        self.build_projected_index(
            name, expected, index_name, target.column, kind, concurrently, access, parts, predicate,
            &mut |primary, row| {
                let row = codec.decode(primary, row, None)?;
                Ok(target.entries_with_notice(codec, primary, row.values(), self.notice)?)
            },
        )
    }

    pub(crate) fn build_projected_index(
        &self,
        name: TableName<'_>,
        expected: RelationVersion,
        index_name: &[u8],
        column: u64,
        kind: IndexKind,
        concurrently: bool,
        access: catalog::IndexAccess,
        parts: Vec<catalog::IndexPart>,
        predicate: Option<Box<query::Expr>>,
        project: &mut crate::index::backfill::IndexKey<'_>,
    ) -> error::Result<Option<IndexBuild>> {
        self.execute(|catalog| {
            let unique = kind != IndexKind::Ordinary;
            if concurrently && matches!(kind, IndexKind::Exclusion(_)) {
                return Err(catalog::Error::UnsupportedConstraint.into());
            }
            let mode = if matches!(kind, IndexKind::Exclusion(_)) {
                catalog_storage::ObjectLockMode::AccessExclusive
            } else if concurrently {
                catalog_storage::ObjectLockMode::ShareUpdateExclusive
            } else {
                catalog_storage::ObjectLockMode::Share
            };
            let mut edit = catalog.lock_index_owner(name, mode)?;
            edit.require_identity(expected)?;
            self.check_relation_use(expected.oid, name.table, "CREATE INDEX")?;
            // Resolve namespace collisions before allocating a root or
            // checking data uniqueness. The catalog key arbitrates concurrent DDL.
            let (oid, tablet, index_name) = catalog.allocate_index(&edit, index_name, false, false)?;
            let index = Index {
                timing: match kind {
                    IndexKind::Exclusion(timing) => timing,
                    _ => Default::default(),
                },
                access,
                exclusion: matches!(kind, IndexKind::Exclusion(_)),
                nulls_not_distinct: kind == IndexKind::UniqueNullsNotDistinct,
                primary: false,
                oid,
                valid: !concurrently, catalog_encoding: None,
                predicate,
                parts,
                tablet,
                column,
                name: index_name,
                unique,
            };
            edit.add_index(index)?;
            edit.advance_index_revision()?;
            let table = edit.table();
            let build = concurrently.then(|| IndexBuild { id: oid, owner: table.version() });
            if concurrently {
                self.storage.register_index(tablet)?;
                self.storage.stage_index_revision(table.tablet, table.revision)?;
            } else {
                let source = IndexSource { tablet: table.tablet, revision: table.revision, online: None };
                let target = self.storage.stage_index(tablet)?;
                let exclusion = if let catalog::IndexAccess::GistExclusion(_) = access {
                    let relation = table.clone().into_descriptor()?.in_schema(&edit.namespace);
                    gist_exclusion(&relation, relation.index_target(oid)?)?
                } else {
                    None
                };
                if matches!(kind, IndexKind::Exclusion(timing) if timing != catalog::ConstraintTiming::Immediate) {
                    let relation = table.clone().into_descriptor()?.in_schema(&edit.namespace);
                    let index = relation.index_target(oid)?;
                    self.backfill_index(target, source, false, None, None, &mut checked_projection(&relation, index, self.notice))?;
                } else {
                    self.backfill_index(target, source, unique, unique.then_some(table), exclusion, project)?;
                }
            }
            catalog.stage_table(edit, TableChange::Index { constraint: false })?;
            Ok(build)
        })
    }

    pub(crate) fn remove_indexes(
        &self,
        catalog: &CatalogEdit<'_>,
        mut edits: Vec<TableEdit>,
        roots: &[ObjectAddress],
        behavior: DropBehavior,
    ) -> error::Result<()> {
        self.delete_objects(catalog, roots, behavior, &mut edits)?;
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

fn checked_projection<'a>(
    table: &'a catalog::Relation, index: &'a row_store::IndexTarget, notice: Option<&'a dyn Fn(String)>,
) -> impl FnMut(&[u8], &[u8]) -> error::Result<storage_row::IndexRows> + 'a {
    let mut seen = table.deferred_index(index.tablet).then(BTreeSet::new);
    move |primary, bytes| {
        let row = table.codec().decode(primary, bytes, None)?;
        if let Some(keys) = &mut seen {
            if index.constraint_key(table.codec(), row.values())?.is_some_and(|key| !keys.insert(key)) {
                return Err(crate::index::backfill::index_build_error(table,
                    row_store::Error::DuplicateKey { tablet: index.tablet }, row.values()));
            }
        }
        Ok(index.entries_with_notice(table.codec(), primary, row.values(), notice)?)
    }
}

fn gist_exclusion(
    relation: &catalog::Relation, target: &row_store::IndexTarget,
) -> error::Result<Option<crate::index::backfill::GistBuild>> {
    let row_store::IndexEncoding::ExclusionOps(ops) = target.encoding else { return Ok(None) };
    let index = relation.index_for_tablet(target.tablet).ok_or(catalog::Error::InvalidCatalog)?;
    let name = String::from_utf8_lossy(&index.name).into_owned();
    let columns = index.exclusion_fields.clone();
    Ok(Some(crate::index::backfill::GistBuild {
        ops, name, schema: relation.schema_name.to_string(), table: relation.name.to_string(), columns,
    }))
}
