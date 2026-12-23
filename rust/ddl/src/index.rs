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
use catalog_storage::IndexSource;
use std::collections::BTreeSet;

/// Projected key and optional covering value for index backfill.
pub struct IndexProjection {
    pub key: Vec<u8>,
    pub value: Option<Vec<u8>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum IndexKind {
    Ordinary,
    Unique,
    UniqueNullsNotDistinct,
    Exclusion(catalog::ConstraintTiming),
}

impl<S: catalog_storage::SchemaChange> Ddl<'_, S> {
    pub fn cluster_table(&self, name: TableName<'_>, index: Option<&str>) -> error::Result<()> {
        self.execute(|catalog| {
            let (edit, sort) = catalog.lock_cluster_table(name, index)?;
            self.rewrite_table(&catalog, edit, sort)
        })
    }

    pub fn vacuum_full(&self, name: TableName<'_>, columns: &[&str]) -> error::Result<()> {
        self.execute(|catalog| {
            let edit = catalog.lock_for_maintenance(name, columns, catalog_storage::ObjectLockMode::AccessExclusive)?;
            self.rewrite_table(&catalog, edit, None)
        })
    }

    fn rebuild_table_indexes(&self, catalog: &CatalogEdit<'_>, edit: TableEdit) -> error::Result<()> {
        if edit.table().has_clustered_primary() {
            // The primary index is the row store. Rebuild all roots in one pass.
            return self.rewrite_table(catalog, edit, None);
        }
        let ids: Vec<_> = edit.table().indexes.iter().map(|index| index.oid).collect();
        if ids.is_empty() {
            return Ok(());
        }
        self.reindex_secondary(catalog, edit, &ids, false)
    }

    pub fn reindex_table(&self, name: TableName<'_>, concurrently: bool) -> error::Result<()> {
        self.execute(|catalog| {
            for edit in catalog.lock_reindex_table(name, concurrently)? {
                self.rebuild_table_indexes(&catalog, edit)?;
            }
            Ok(())
        })
    }

    pub fn reindex_schema(&self, schema: &str) -> error::Result<()> {
        self.execute(|catalog| {
            for edit in catalog.lock_reindex_schema(schema)? {
                self.rebuild_table_indexes(&catalog, edit)?;
            }
            Ok(())
        })
    }

    fn rewrite_table(
        &self, catalog: &CatalogEdit<'_>, mut edit: TableEdit, sort: Option<catalog::Oid>,
    ) -> error::Result<()> {
        let source = edit.table().clone().into_descriptor()?;
        let schema = edit.table().schema().clone();
        let action = super::columns::StorageAction::Rewrite;
        let retired = self.stage_altered_layout(catalog, &mut edit, &schema, action)?;
        let target = edit.table().clone().into_descriptor()?;
        catalog.stage_table(edit, TableChange::Storage)?;
        if let Some(id) = sort {
            self.cluster_heap(&source, &target, id)?;
            self.retire(&retired)
        } else {
            self.apply_rows(super::rewrite::RowWork {
                source, target, schema, action, retired,
                checks: Vec::new(), transforms: Default::default(),
                generated: Vec::new(), identities: Vec::new(),
            })
        }
    }

    fn cluster_heap(
        &self, source: &catalog::Relation, target: &catalog::Relation, id: catalog::Oid,
    ) -> error::Result<()> {
        let index = source.index_target(id)?;
        let read = self.storage.read(source.leaf()?.base.tablet)?;
        let mut rows = row_store::scan(source.codec(), &read, None, None)?;
        let mut sorted = Vec::new();
        while let Some(row) = rows.advance()? {
            let primary = row_store::row_key(source.codec(), row.values())?;
            let mut entries = index.entries_with_notice(source.codec(), &primary, row.values(), self.notice)?;
            let key = entries.pop().ok_or(catalog::Error::InvalidCatalog)?.key;
            sorted.push((key, row));
        }
        sorted.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        let leaf = target.leaf()?;
        self.storage.with_statement(|statement| {
            let writer = row_store::RowWriter::new(statement);
            for (_, row) in sorted {
                writer.insert_rewritten_with_notice(leaf, row.values(), self.notice)
                    .map_err(|error| super::index_backfill::index_build_error(target, error, row.values()))?;
            }
            Ok(())
        })
    }

    pub(super) fn rebuild_record_indexes(&self, indexes: catalog::RecordIndexes) -> error::Result<()> {
        if indexes.is_empty() {
            return Ok(());
        }
        self.with_catalog(|catalog| {
            for (edit, ids) in indexes.stage(&catalog)? {
                self.reindex_secondary(&catalog, edit, &ids, false)?;
            }
            Ok(())
        })
    }

    fn reindex_secondary(
        &self,
        catalog: &CatalogEdit<'_>,
        mut edit: TableEdit,
        ids: &[catalog::Oid],
        concurrent: bool,
    ) -> error::Result<()> {
        let roots = catalog.new_tablets(ids.len())?;
        let retired = edit.replace_index_roots(ids, &roots)?;
        let table = edit.table();
        let source = table.clone().into_descriptor()?.in_schema(&edit.namespace);
        for &id in ids {
            let index = source.index_target(id)?;
            let target = self.storage.stage_index(index.tablet)?;
            let exclusion = gist_exclusion(&source, index)?;
            if concurrent && (exclusion.is_some() || source.deferred_index(index.tablet)) {
                return Err(catalog::Error::UnsupportedConstraint.into());
            }
            let mut project = checked_projection(&source, index, self.notice);
            let input = IndexSource {
                tablet: table.tablet,
                revision: table.revision,
                concurrent_lock: concurrent.then(|| catalog.index_build_lock(table.oid)).transpose()?,
            };
            if index.encoding == row_store::IndexEncoding::Brin {
                self.backfill_brin(catalog, target, input, index.tablet, &mut project)?;
            } else {
                self.backfill_index(target, input, index.unique, index.unique.then_some(table), exclusion, &mut project)?;
            }
            catalog.publish_rebuilt_index(id)?;
        }
        catalog.stage_table(edit, TableChange::Storage)?;
        self.retire(&retired)
    }

    pub fn finish_index_build(&self, id: catalog::Oid) -> error::Result<()> {
        self.execute(|catalog| {
            let edit = catalog.lock_index_table(id, true)?;
            self.reindex_secondary(&catalog, edit, &[id], true)
        })
    }

    pub fn reindex(&self, name: TableName<'_>, concurrently: bool) -> error::Result<()> {
        self.execute(|catalog| {
            for (edit, secondary) in catalog.lock_reindex(name, concurrently)? {
                if let Some(id) = secondary {
                    self.reindex_secondary(&catalog, edit, &[id], concurrently)?;
                } else {
                    self.reindex_primary(&catalog, edit)?;
                }
            }
            Ok(())
        })
    }

    fn reindex_primary(&self, catalog: &CatalogEdit<'_>, mut edit: TableEdit) -> error::Result<()> {
        let source = edit.table().clone().into_descriptor()?;
        let new = catalog.new_tablets(1)?[0];
        let old = edit.replace_primary_root(new)?;
        let table = edit.table();
        // A clustered primary key owns the row storage. Secondary
        // keys refer to unchanged primary values, not row addresses.
        self.storage.stage_roots(&[new])?;
        self.stage_layout(new, table.schema())?;
        let mut base = table.clone();
        base.indexes.clear();
        let dest = base.into_descriptor()?;
        self.apply_rows(super::rewrite::RowWork {
            source,
            target: dest,
            schema: table.schema().clone(),
            checks: Vec::new(),
            transforms: Default::default(),
            generated: Vec::new(),
            identities: Vec::new(),
            action: super::columns::StorageAction::Rewrite,
            retired: Vec::new(),
        })?;
        catalog.stage_table(edit, TableChange::Storage)?;
        self.retire(&[old])
    }

    pub fn drop_indexes(
        &self,
        mut names: Vec<TableName<'_>>,
        concurrently: bool,
        if_exists: bool,
        behavior: DropBehavior,
    ) -> error::Result<()> {
        if concurrently && (names.len() > 1 || matches!(behavior, DropBehavior::Cascade)) {
            return Err(catalog::Error::UnsupportedConstraint.into());
        }
        names.sort_unstable_by_key(|n| (n.schema, n.table));
        names.dedup_by_key(|n| (n.schema, n.table));
        self.execute(|catalog| {
            let mut owners = BTreeSet::new();
            let mut roots = Vec::new();
            for name in names {
                let (owner, address) = match catalog.index_for_drop(name) {
                    Err(catalog::Error::IndexNotFound | catalog::Error::SchemaNotFound)
                        if if_exists =>
                    {
                        continue
                    }
                    result => result?,
                };
                if concurrently && catalog.concurrent_index_drop(address)? {
                    let edit = catalog.lock_concurrent_index_drop(
                        TableName { schema: name.schema, table: &owner }, address,
                    )?;
                    return self.remove_indexes(catalog, vec![edit], &[address], behavior);
                }
                owners.insert((name.schema, owner));
                roots.push(address);
            }
            let mut edits = Vec::new();
            for (schema, table) in owners {
                let owner = TableName { schema, table: &table };
                if catalog.lock_partition_tree(owner)?.is_none() {
                    edits.push(catalog.lock_index_owner(owner, catalog_storage::ObjectLockMode::AccessExclusive)?);
                }
            }
            self.remove_indexes(catalog, edits, &roots, behavior)
        })
    }

    pub fn choose_index_name(&self, name: TableName<'_>, fields: &[&str], exclusion: bool) -> error::Result<String> {
        self.with_catalog(|catalog| Ok(catalog.choose_index_name(name, fields, exclusion)?))
    }

    pub fn attach_index(&self, parent: TableName<'_>, child: TableName<'_>) -> error::Result<()> {
        self.execute(|edit| Ok(edit.attach_index(parent, child)?))
    }

    pub fn create_index_tree(
        &self, name: TableName<'_>, expected: RelationVersion, index: &[u8], access: catalog::IndexAccess, only: bool, unique: bool, nulls_not_distinct: bool,
        parts: Vec<catalog::IndexPart>, predicate: Option<Box<query::Expr>>,
    ) -> error::Result<()> {
        self.execute(|catalog| {
            self.check_relation_use(expected.oid, name.table, "CREATE INDEX")?;
            let builds = catalog.create_index_tree(name, expected, index, access, only, unique, nulls_not_distinct, parts, predicate)?;
            self.populate_indexes(builds)
        })
    }

    pub(super) fn stage_partition_keys(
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

    pub(super) fn inherit_indexes(&self, name: TableName<'_>) -> error::Result<()> {
        self.with_catalog(|catalog| self.populate_indexes(catalog.inherit_indexes(name)?))?;
        // The referenced partition's unique index must be attached before
        // its foreign key action triggers can link to that index.
        self.with_catalog(|catalog| Ok(catalog.inherit_foreign_keys(name)?))
    }

    pub(super) fn populate_indexes(&self, builds: Vec<catalog::IndexBuild>) -> error::Result<()> {
        for catalog::IndexBuild { relation, indexes } in builds {
            let revision = relation.version().revision;
            let source = relation.leaf()?.base.tablet;
            for oid in indexes {
                let index = relation.index_target(oid)?;
                let target = self.storage.stage_index(index.tablet)?;
                self.backfill_index(target, IndexSource {
                    tablet: source, revision, concurrent_lock: None,
                }, index.unique, None, gist_exclusion(&relation, index)?,
                    &mut checked_projection(&relation, index, self.notice))?;
            }
        }
        Ok(())
    }

    pub fn create_index(
        &self,
        name: TableName<'_>,
        expected: RelationVersion,
        codec: &row_store::RowCodec,
        index_name: &[u8],
        column_name: &[u8],
        kind: IndexKind,
        concurrently: bool,
    ) -> error::Result<()> {
        let column = codec.index_column(column_name)?;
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
        ).map(drop)
    }

    /// Execute a projection against the locked source revision.
    pub fn create_index_with<'n>(
        &self,
        name: impl Into<TableName<'n>>,
        expected: RelationVersion,
        index_name: &[u8],
        column: u64,
        kind: IndexKind,
        concurrently: bool,
        mut project: impl FnMut(&[u8], &[u8]) -> error::Result<Option<IndexProjection>>,
    ) -> error::Result<()> {
        self.build_projected_index(
            name.into(),
            expected,
            index_name,
            column,
            kind,
            concurrently,
            catalog::IndexAccess::Btree,
            Vec::new(),
            None,
            |key, row| Ok(project(key, row)?.into_iter()
                .map(|entry| storage_row::IndexRow { key: entry.key, value: entry.value })
                .collect()),
        ).map(|_| ())
    }

    pub fn create_projected_index(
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
    ) -> error::Result<Option<catalog::Oid>> {
        self.build_projected_index(
            name, expected, index_name, target.column, kind, concurrently, access, parts, predicate,
            |primary, row| {
                let row = codec.decode(primary, row, None)?;
                Ok(target.entries_with_notice(codec, primary, row.values(), self.notice)?)
            },
        )
    }

    fn build_projected_index(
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
        mut project: impl FnMut(&[u8], &[u8]) -> error::Result<storage_row::IndexRows>,
    ) -> error::Result<Option<catalog::Oid>> {
        self.execute(|catalog| {
            let unique = kind != IndexKind::Ordinary;
            let separate_build = concurrently && !unique && access == catalog::IndexAccess::Btree
                && parts.iter().any(|part| matches!(part, catalog::IndexPart::Expression(..)));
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
            let target = self.storage.stage_index(tablet)?;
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
                ready: !separate_build, catalog_encoding: None,
                predicate,
                parts,
                tablet,
                column,
                name: index_name,
                unique,
            };
            edit.add_index(index)?;
            edit.advance_revision()?;
            let table = edit.table();
            let source = IndexSource {
                tablet: table.tablet,
                revision: table.revision,
                concurrent_lock: concurrently.then(|| catalog.index_build_lock(table.oid)).transpose()?,
            };
            if !separate_build {
                let exclusion = if let catalog::IndexAccess::GistExclusion(_) = access {
                    let relation = table.clone().into_descriptor()?.in_schema(&edit.namespace);
                    gist_exclusion(&relation, relation.index_target(oid)?)?
                } else {
                    None
                };
                if access == catalog::IndexAccess::Brin {
                    self.backfill_brin(&catalog, target, source, tablet, &mut project)?;
                } else if matches!(kind, IndexKind::Exclusion(timing) if timing != catalog::ConstraintTiming::Immediate) {
                    let relation = table.clone().into_descriptor()?.in_schema(&edit.namespace);
                    let index = relation.index_target(oid)?;
                    self.backfill_index(target, source, false, None, None, &mut checked_projection(&relation, index, self.notice))?;
                } else {
                    self.backfill_index(target, source, unique, unique.then_some(table), exclusion, &mut project)?;
                }
            }
            catalog.stage_table(edit, TableChange::Index { constraint: false })?;
            Ok(separate_build.then_some(oid))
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

fn checked_projection<'a>(
    table: &'a catalog::Relation, index: &'a row_store::IndexTarget, notice: Option<&'a dyn Fn(String)>,
) -> impl FnMut(&[u8], &[u8]) -> error::Result<storage_row::IndexRows> + 'a {
    let mut seen = table.deferred_index(index.tablet).then(BTreeSet::new);
    move |primary, bytes| {
        let row = table.codec().decode(primary, bytes, None)?;
        if let Some(keys) = &mut seen {
            if index.constraint_key(table.codec(), row.values())?.is_some_and(|key| !keys.insert(key)) {
                return Err(super::index_backfill::index_build_error(table,
                    row_store::Error::DuplicateKey { tablet: index.tablet }, row.values()));
            }
        }
        Ok(index.entries_with_notice(table.codec(), primary, row.values(), notice)?)
    }
}

fn gist_exclusion(
    relation: &catalog::Relation, target: &row_store::IndexTarget,
) -> error::Result<Option<super::index_backfill::GistBuild>> {
    let row_store::IndexEncoding::ExclusionOps(ops) = target.encoding else { return Ok(None) };
    let index = relation.index_for_tablet(target.tablet).ok_or(catalog::Error::InvalidCatalog)?;
    let name = String::from_utf8_lossy(&index.name).into_owned();
    let columns = index.exclusion_fields.clone();
    Ok(Some(super::index_backfill::GistBuild {
        ops, name, schema: relation.schema_name.to_string(), table: relation.name.to_string(), columns,
    }))
}
