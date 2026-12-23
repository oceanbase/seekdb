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
use std::collections::BTreeSet;
use storage_row::RowRead;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum IndexKind {
    Ordinary,
    Unique,
    UniqueNullsNotDistinct,
    Exclusion,
}

impl<S: catalog_storage::SchemaChange> Ddl<'_, S> {
    pub fn cluster_table(&self, name: TableName<'_>, index: Option<&str>) -> error::Result<()> {
        self.execute(|catalog| {
            let (edit, secondary) = catalog.lock_cluster_table(name, index)?;
            match secondary {
                Some(id) => self.cluster_secondary(&catalog, edit, id),
                None => self.rewrite_table(&catalog, edit),
            }
        })
    }

    fn cluster_secondary(
        &self, catalog: &CatalogEdit<'_>, mut edit: TableEdit, id: catalog::Oid,
    ) -> error::Result<()> {
        use std::ops::Bound::Unbounded;
        let source = edit.table().clone().into_descriptor()?;
        let index = source.index_target(id)?;
        let read = self.storage.read(edit.table().tablet)?;
        let rows = read.scan(storage_row::ScanRange {
            lower: Unbounded, upper: Unbounded, reverse: false, limit: usize::MAX,
        })?;
        let mut ordered = Vec::new();
        for row in rows {
            // Only hidden row ids can be reassigned in secondary-key order.
            if edit.table().schema().primary_key().is_some() {
                return Err(catalog::Error::UnsupportedConstraint.into());
            }
            let (key, data) = row?;
            let values = source.codec().decode(&key, &data, None)?.into_values();
            let entry = index.entry(source.codec(), &key, &values)?.ok_or(catalog::Error::InvalidCatalog)?;
            ordered.push((entry.key, values));
        }
        drop(read);
        ordered.sort_by(|a, b| a.0.cmp(&b.0));
        let schema = edit.table().schema().clone();
        let retired = self.stage_altered_layout(catalog, &mut edit, &schema, super::columns::StorageAction::Rewrite)?;
        let target = edit.table().clone().into_descriptor()?;
        catalog.stage_table(edit, TableChange::Storage)?;
        self.storage.with_statement(|statement| {
            let writer = row_store::RowWriter::new(statement);
            for (_, values) in ordered {
                writer.insert(target.leaf()?, &values)?;
            }
            Ok(())
        })?;
        self.retire(&retired)
    }

    fn rewrite_table(&self, catalog: &CatalogEdit<'_>, mut edit: TableEdit) -> error::Result<()> {
        let source = edit.table().clone().into_descriptor()?;
        let schema = edit.table().schema().clone();
        let action = super::columns::StorageAction::Rewrite;
        let retired = self.stage_altered_layout(catalog, &mut edit, &schema, action)?;
        let target = edit.table().clone().into_descriptor()?;
        catalog.stage_table(edit, TableChange::Storage)?;
        self.apply_rows(super::rewrite::RowWork {
            source, target, schema, action, retired,
            checks: Vec::new(), transforms: Default::default(),
            generated: Vec::new(), identities: Vec::new(),
        })
    }

    fn rebuild_table_indexes(&self, catalog: &CatalogEdit<'_>, edit: TableEdit) -> error::Result<()> {
        if edit.table().schema().primary_key().is_some() {
            // The primary index is the row store. Rebuild all roots in one pass.
            return self.rewrite_table(catalog, edit);
        }
        let ids: Vec<_> = edit.table().indexes.iter().map(|index| index.oid).collect();
        if ids.is_empty() {
            return Ok(());
        }
        self.reindex_secondary(catalog, edit, &ids)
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

    pub(super) fn rebuild_record_indexes(&self, indexes: catalog::RecordIndexes) -> error::Result<()> {
        if indexes.is_empty() {
            return Ok(());
        }
        self.with_catalog(|catalog| {
            for (edit, ids) in indexes.stage(&catalog)? {
                self.reindex_secondary(&catalog, edit, &ids)?;
            }
            Ok(())
        })
    }

    fn reindex_secondary(
        &self,
        catalog: &CatalogEdit<'_>,
        mut edit: TableEdit,
        ids: &[catalog::Oid],
    ) -> error::Result<()> {
        let roots = catalog.new_tablets(ids.len())?;
        let retired = edit.replace_index_roots(ids, &roots)?;
        let table = edit.table();
        let source = table.clone().into_descriptor()?;
        for &id in ids {
            let index = source.index_target(id)?;
            let target = self.storage.stage_index(index.tablet)?;
            self.backfill_projected(
                catalog, target, table, index.unique,
                (index.encoding == row_store::IndexEncoding::Brin).then_some(index.tablet),
                |key, row| Ok(index.backfill(source.codec(), key, row)?),
            )?;
        }
        catalog.stage_table(edit, TableChange::Storage)?;
        self.retire(&retired)
    }

    pub fn reindex(&self, name: TableName<'_>, concurrently: bool) -> error::Result<()> {
        self.execute(|catalog| {
            for (edit, secondary) in catalog.lock_reindex(name, concurrently)? {
                if let Some(id) = secondary {
                    self.reindex_secondary(&catalog, edit, &[id])?;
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
                let owner = TableName { schema, table: &table };
                if catalog.lock_partition_tree(owner)?.is_none() {
                    edits.push(catalog.lock_index_target(owner, catalog_storage::ObjectLockMode::AccessExclusive)?);
                }
            }
            self.remove_indexes(catalog, edits, &roots, behavior)
        })
    }

    pub fn choose_index_name(&self, name: TableName<'_>, fields: &[&str], exclusion: bool) -> error::Result<String> {
        self.with_catalog(|catalog| Ok(catalog.choose_index_name(name, fields, exclusion)?))
    }

    pub fn create_index_tree(
        &self, name: TableName<'_>, expected: RelationVersion, index: &[u8], unique: bool, nulls_not_distinct: bool,
        parts: Vec<catalog::IndexPart>, predicate: Option<Box<query::Expr>>,
    ) -> error::Result<()> {
        self.execute(|catalog| {
            let builds = catalog.create_index_tree(name, expected, index, unique, nulls_not_distinct, parts, predicate)?;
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
        self.with_catalog(|catalog| self.populate_indexes(catalog.inherit_indexes(name)?))
    }

    pub(super) fn populate_indexes(&self, builds: Vec<catalog::IndexBuild>) -> error::Result<()> {
        for catalog::IndexBuild { relation, indexes } in builds {
            let revision = relation.version().revision;
            let source = relation.leaf()?.base.tablet;
            for oid in indexes {
                let index = relation.index_target(oid)?;
                let target = self.storage.stage_index(index.tablet)?;
                self.backfill_index(target, source, revision, index.unique, None,
                    &mut |key, row| Ok(index.backfill(relation.codec(), key, row)?))?;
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
        self.build_projected_index(
            name.into(),
            expected,
            index_name,
            column,
            kind,
            catalog::IndexAccess::Btree,
            Vec::new(),
            None,
            |key, row| Ok(project(key, row)?.map(storage_row::IndexRow::key_only)),
        )
    }

    pub fn create_projected_index(
        &self,
        name: TableName<'_>,
        expected: RelationVersion,
        index_name: &[u8],
        kind: IndexKind,
        access: catalog::IndexAccess,
        parts: Vec<catalog::IndexPart>,
        predicate: Option<Box<query::Expr>>,
        target: &row_store::IndexTarget,
        codec: &row_store::RowCodec,
    ) -> error::Result<()> {
        self.build_projected_index(
            name, expected, index_name, target.column, kind, access, parts, predicate,
            |primary, row| Ok(target.backfill(codec, primary, row)?),
        )
    }

    fn build_projected_index(
        &self,
        name: TableName<'_>,
        expected: RelationVersion,
        index_name: &[u8],
        column: u64,
        kind: IndexKind,
        access: catalog::IndexAccess,
        parts: Vec<catalog::IndexPart>,
        predicate: Option<Box<query::Expr>>,
        project: impl FnMut(&[u8], &[u8]) -> error::Result<Option<storage_row::IndexRow>>,
    ) -> error::Result<()> {
        self.execute(|catalog| {
            let unique = kind != IndexKind::Ordinary;
            let mode = if kind == IndexKind::Exclusion {
                catalog_storage::ObjectLockMode::AccessExclusive
            } else {
                catalog_storage::ObjectLockMode::Share
            };
            let mut edit = catalog.lock_index_target(name, mode)?;
            edit.require_identity(expected)?;
            // Resolve namespace collisions before allocating a root or
            // checking data uniqueness. The catalog key arbitrates concurrent DDL.
            let (oid, tablet, index_name) = catalog.allocate_index(&edit, index_name, false, false)?;
            let target = self.storage.stage_index(tablet)?;
            let index = Index {
                access,
                exclusion: kind == IndexKind::Exclusion,
                nulls_not_distinct: kind == IndexKind::UniqueNullsNotDistinct,
                primary: false,
                oid,
                catalog_encoding: None,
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
            self.backfill_projected(
                &catalog, target, table, unique,
                (access == catalog::IndexAccess::Brin).then_some(tablet), project,
            )?;
            catalog
                .stage_table(edit, TableChange::Index { constraint: false })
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
