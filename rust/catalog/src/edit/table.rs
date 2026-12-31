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

use super::*;
use crate::RelationEstimates;
use sql_types::postgres::acl::Privileges;

pub struct TableEdit {
    pub(super) before: Class,
    pub(super) table: Table,
    // Only granted while locking an entire partition tree for ALTER.
    pub(super) inherited: bool,
    pub namespace: String,
}

impl TableEdit {
    pub fn table(&self) -> &Table {
        &self.table
    }

    pub fn require_identity(&self, expected: RelationVersion) -> Result<(), Error> {
        if self.table.version() != expected {
            return Err(Error::Transaction(error::transaction::Failure::StaleSchema));
        }
        Ok(())
    }

    /// Preserve the adopted index identity but retire its storage together
    /// with the old base tablet when the table is rewritten.
    pub fn cluster_existing_index(&mut self, oid: Oid) -> Result<TabletId, Error> {
        let slot = self.table.indexes.iter().position(|i| i.oid == oid && i.unique)
            .ok_or(Error::IndexNotFound)?;
        self.table.primary_index_oid = Some(oid);
        Ok(self.table.indexes.remove(slot).tablet)
    }

    pub fn replace_tablets(&mut self, tablets: &[TabletId]) -> Result<(), Error> {
        let [base, indexes @ ..] = tablets else {
            return Err(Error::InvalidCatalog);
        };
        if indexes.len() != self.table.indexes.len() {
            return Err(Error::InvalidCatalog);
        }
        self.advance_revision()?;
        self.table.tablet = *base;
        for (index, &tablet) in self.table.indexes.iter_mut().zip(indexes) {
            index.tablet = tablet;
        }
        Ok(())
    }

    pub fn replace_index_roots(
        &mut self, ids: &[Oid], roots: &[TabletId],
    ) -> Result<Vec<TabletId>, Error> {
        if ids.is_empty() || ids.len() != roots.len() {
            return Err(Error::InvalidCatalog);
        }
        self.advance_index_revision()?;
        ids.iter().zip(roots).map(|(&oid, &root)| {
            let index = self.table.indexes.iter_mut().find(|index| index.oid == oid)
                .ok_or(Error::IndexNotFound)?;
            index.valid = true;
            Ok(std::mem::replace(&mut index.tablet, root))
        }).collect()
    }

    pub fn rewrite(
        &mut self,
        tablets: &[TabletId],
        columns: &VersionedColumns,
    ) -> Result<(), Error> {
        self.replace_tablets(tablets)?;
        self.table.schema = columns.clone();
        Ok(())
    }

    pub fn revise(&mut self, columns: &VersionedColumns) -> Result<(), Error> {
        self.advance_revision()?;
        self.table.schema = columns.clone();
        Ok(())
    }

    pub fn add_index(&mut self, index: Index) -> Result<(), Error> {
        if index.name.is_empty() || index.name.len() > u32::MAX as usize {
            return Err(Error::InvalidCatalog);
        }
        if self
            .table
            .indexes
            .iter()
            .any(|other| other.name == index.name)
        {
            return Err(Error::IndexExists);
        }
        // Reject before backfill: physical images contain no virtual value.
        let schema = self.table.schema();
        for column in schema
            .columns
            .iter()
            .filter(|c| c.definition.storage.virtual_only && c.lifetime.contains(schema.generation))
        {
            let id = column.definition.storage.id;
            if index.column == id
                || index.predicate.as_ref().is_some_and(|expr| expr.explicitly_references_column(query::CatalogColumnId(id)))
                || index.parts.iter().any(|part| match part {
                    crate::IndexPart::Column(key, _) | crate::IndexPart::Included(key) => *key == id,
                    crate::IndexPart::Expression(expr, _) => {
                        expr.value.explicitly_references_column(query::CatalogColumnId(id))
                    }
                })
            {
                return Err(Error::VirtualIndex);
            }
        }
        self.table.indexes.push(index);
        Ok(())
    }

    /// The clustered primary index owns the rows, so its new root also
    /// becomes the base tablet. Secondary entries hold primary keys rather
    /// than physical addresses and stay valid.
    pub fn replace_clustered_root(&mut self, root: TabletId) -> Result<TabletId, Error> {
        if self.table.clustered_index().is_none() {
            return Err(Error::InvalidCatalog);
        }
        self.advance_index_revision()?;
        Ok(std::mem::replace(&mut self.table.tablet, root))
    }

    /// Index additions and root replacements that keep every row require a
    /// fresh write descriptor, but preserve the prepared statement's target.
    pub fn advance_index_revision(&mut self) -> Result<(), Error> {
        self.advance_revision()?;
        self.table.index_revisions += 1;
        Ok(())
    }

    pub fn advance_revision(&mut self) -> Result<(), Error> {
        self.table.revision = self.table.next_revision()?;
        Ok(())
    }
}

/// Parents precede their children so scans can feed all ancestor samples
/// and a reverse traversal can publish cardinalities bottom-up.
pub struct MaintenanceTarget {
    pub(super) class: Class,
    pub(super) heap: Option<Table>,
    pub parent: Option<usize>,
    pub count: u64,
    pub(super) ranges: Option<Vec<u8>>,
    pub sample: Option<StatisticsSample>,
}

impl MaintenanceTarget {
    pub fn heap(&self) -> Option<&Table> {
        self.heap.as_ref()
    }
}

impl CatalogEdit<'_> {
    pub fn lock_maintenance(
        &self,
        name: TableName<'_>,
        columns: &[&str],
        analyze_target: Option<i64>,
    ) -> Result<Vec<MaintenanceTarget>, Error> {
        let mode = catalog_storage::ObjectLockMode::ShareUpdateExclusive;
        let read = self.writer().read;
        let class = self.relation_target(read, name)?.ok_or(Error::TableNotFound)?;
        if !matches!(class.relkind.as_str(), "r" | "p") {
            return Err(Error::WrongObjectType);
        }
        // VACUUM and ANALYZE also allow the database owner on non-shared tables.
        if !read.relation_rights(&class, self.actor)?.contains(Privileges::MAINTAIN)
            && !read.role_privilege(self.actor, Role::DATABASE_OWNER, "USAGE")?
        {
            return Ok(Vec::new());
        }
        let root = self.lock_relation_path(class, mode)?;
        if root.oid < Oid(crate::FIRST) {
            return Err(Error::WrongObjectType);
        }
        if !columns.is_empty() {
            let attrs = read.attributes(root.oid)?;
            for column in columns {
                if !attrs.iter().any(|a| a.attisdropped == 0 && a.attname == *column) {
                    return Err(Error::UnknownAttribute((*column).into(), name.table.into()));
                }
            }
        }
        let mut targets = Vec::new();
        let mut seen = std::collections::BTreeSet::new();
        let mut pending = vec![(root, None)];
        while let Some((class, parent)) = pending.pop() {
            if !seen.insert(class.oid) {
                return Err(Error::InvalidCatalog);
            }
            let heap = if class.relkind == "p" {
                for link in read.children::<Inheritance>(Oid(2187), class.oid)? {
                    if link.inhdetachpending == 0 {
                        let child = self.lock_child(link.inhrelid, mode)?;
                        pending.push((child, Some(targets.len())));
                    }
                }
                None
            } else {
                Some(read.open(&class)?)
            };
            let mut target = MaintenanceTarget { class, heap, parent, count: 0, ranges: None, sample: None };
            if let Some(default_target) = analyze_target {
                target.sample = self.statistics_sample(&target, columns, default_target)?;
            }
            targets.push(target);
        }
        Ok(targets)
    }

    pub fn lock_for_maintenance(
        &self, name: TableName<'_>, columns: &[&str], mode: catalog_storage::ObjectLockMode,
    ) -> Result<TableEdit, Error> {
        let class = self.lock_with_privilege(
            name, &["r"], mode, Privileges::MAINTAIN,
        )?;
        let edit = self.open_locked(class, name.schema)?;
        if edit.before.oid < Oid(crate::FIRST) {
            return Err(Error::WrongObjectType);
        }
        let schema = edit.table().schema();
        for column in columns {
            if !schema.columns.iter().any(|c| c.definition.visible
                && c.lifetime.contains(schema.generation)
                && c.definition.name == column.as_bytes())
            {
                return Err(Error::UnknownAttribute((*column).into(), name.table.into()));
            }
        }
        Ok(edit)
    }

    pub fn publish_cardinality(&self, target: MaintenanceTarget) -> Result<(), Error> {
        // Express the same persisted bytes as pg_relation_size in PostgreSQL blocks.
        // A partitioned parent has an inherited row estimate and no storage of its own.
        const BLOCK_BYTES: u64 = 8192;
        let pages = match target.heap {
            Some(heap) => {
                let bytes = self.snapshot.sstable_bytes(heap.tablet)?;
                i32::try_from(bytes / BLOCK_BYTES).unwrap_or(i32::MAX)
            }
            None => -1,
        };
        let estimates = RelationEstimates { tuples: target.count as f32, pages };
        self.set_cardinality(target.class, estimates, target.ranges)
    }

    /// A direct update of pg_class must follow the same invalidation path
    /// as ANALYZE, including for relations that are themselves catalogs.
    pub fn update_cardinality(
        &self, oid: Oid, before: RelationEstimates, after: RelationEstimates,
    ) -> Result<(), Error> {
        let old = self.writer().read.require::<Class>(oid)?;
        let locked = self.lock_resolved(old, catalog_storage::ObjectLockMode::ShareUpdateExclusive, None)?;
        if locked.reltuples != before.tuples.into() || locked.relpages != i64::from(before.pages) {
            return Err(Error::Transaction(error::transaction::Failure::StaleSchema));
        }
        self.set_cardinality(locked, after, None)
    }

    fn set_cardinality(&self, old: Class, estimates: RelationEstimates, ranges: Option<Vec<u8>>) -> Result<(), Error> {
        let mut new = old.clone();
        new.reltuples = estimates.tuples.into();
        new.relpages = estimates.pages.into();
        if let Some(ranges) = ranges { new._ranges = ranges; }
        if old != new {
            let writer = self.writer();
            writer.change(Some(&old), Some(&new))?;
            writer.invalidate_relation(old.oid)?;
        }
        Ok(())
    }

    pub fn table(&self, name: TableName<'_>) -> Result<TableEdit, Error> {
        self.lock_table(name, catalog_storage::ObjectLockMode::AccessExclusive)
    }

    pub fn lock_index_owner(
        &self, name: TableName<'_>, mode: catalog_storage::ObjectLockMode,
    ) -> Result<TableEdit, Error> {
        let before = self.lock_definition(name, &["r"], mode)?;
        self.open_locked(before, name.schema)
    }

    pub fn lock_table(
        &self,
        name: TableName<'_>,
        mode: catalog_storage::ObjectLockMode,
    ) -> Result<TableEdit, Error> {
        let before = self.lock_class(name, "r", mode)?;
        self.open_locked(before, name.schema)
    }

    pub(super) fn open_locked(&self, before: Class, namespace: &str) -> Result<TableEdit, Error> {
        let table = self.writer().read.open(&before)?;
        Ok(TableEdit {
            before,
            table,
            inherited: false,
            namespace: namespace.into(),
        })
    }

    pub(super) fn lock_class(
        &self,
        name: TableName<'_>,
        expected: &str,
        mode: catalog_storage::ObjectLockMode,
    ) -> Result<Class, Error> {
        self.lock_definition(name, &[expected], mode)
    }

    pub(super) fn lock_definition(
        &self,
        name: TableName<'_>,
        kinds: &[&str],
        mode: catalog_storage::ObjectLockMode,
    ) -> Result<Class, Error> {
        self.lock_checked(name, kinds, mode, |class| self.require_owner(class))
    }

    pub(super) fn lock_with_privilege(
        &self,
        name: TableName<'_>,
        kinds: &[&str],
        mode: catalog_storage::ObjectLockMode,
        required: Privileges,
    ) -> Result<Class, Error> {
        self.lock_checked(name, kinds, mode, |class| {
            self.writer().read.require_privileges(class, self.actor, required)?;
            Ok(())
        })
    }

    pub(super) fn lock_checked(
        &self,
        name: TableName<'_>,
        kinds: &[&str],
        mode: catalog_storage::ObjectLockMode,
        check: impl FnOnce(&Class) -> Result<(), Error>,
    ) -> Result<Class, Error> {
        let r = self.writer().read;
        let before = self.relation_target(r, name)?.ok_or(Error::TableNotFound)?;
        if !kinds.contains(&before.relkind.as_str()) {
            return Err(Error::WrongObjectType);
        }
        check(&before)?;
        self.lock_relation_path(before, mode)
    }

    pub(super) fn lock_relation_path(&self, before: Class, mode: catalog_storage::ObjectLockMode) -> Result<Class, Error> {
        let parents = self.writer().read.partition_parents(&before)?;
        for parent in parents.iter().rev() {
            self.catalog
                .lock_relation(self.tx, parent.oid, mode, false)?;
        }
        self.lock_resolved(before, mode, Some(&parents))
    }

    /// The caller already locked the path through the owning parent.
    /// Walking it again for each child would turn a chain into quadratic work.
    pub(super) fn lock_child(&self, id: Oid, mode: catalog_storage::ObjectLockMode) -> Result<Class, Error> {
        let r = self.writer().read;
        let class = r.require::<Class>(id)?;
        if !matches!(class.relkind.as_str(), "r" | "p") || class.relispartition == 0 {
            return Err(Error::InvalidCatalog);
        }
        let ns = r.require::<Namespace>(class.relnamespace)?;
        self.relation_namespace(r, &ns.nspname)?;
        self.lock_resolved(class, mode, None)
    }

    pub(super) fn lock_resolved(
        &self,
        before: Class,
        mode: catalog_storage::ObjectLockMode,
        parents: Option<&[Class]>,
    ) -> Result<Class, Error> {
        self.catalog
            .lock_relation(self.tx, before.oid, mode, false)?;
        let latest = self.tx.view()?;
        if latest.version() != self.snapshot.version() {
            let current = self.catalog.local(latest.as_ref());
            // Creating a view adds incoming edges without revising pg_class.
            // Rebind after a lock wait if the deletion closure could change.
            let object = ObjectAddress::relation(before.oid);
            if current
                .class(&before.relname, before.relnamespace)?
                .as_ref()
                != Some(&before)
                || match parents {
                    Some(path) => current.partition_parents(&before)? != path,
                    None => false,
                }
                || (mode == catalog_storage::ObjectLockMode::AccessExclusive
                    && (self.writer().read.incoming(object)? != current.incoming(object)?
                        || (before.reltype != Oid::INVALID
                            && self.writer().read.type_references(before.reltype)?
                                != current.type_references(before.reltype)?)))
                || (matches!(mode, catalog_storage::ObjectLockMode::AccessExclusive | catalog_storage::ObjectLockMode::ShareUpdateExclusive)
                    && self.writer().read.children::<Description>(Oid(2675),before.oid)? != current.children::<Description>(Oid(2675),before.oid)?)
            {
                return Err(Error::Transaction(error::transaction::Failure::StaleSchema));
            }
        }
        Ok(before)
    }

    pub fn stage_rename_table(&self, from: TableName<'_>, to: TableName<'_>) -> Result<(), Error> {
        if from.schema != to.schema {
            return Err(Error::InvalidCatalog);
        }
        let before =
            self.lock_definition(from, &["r", "p", "S"], catalog_storage::ObjectLockMode::AccessExclusive)?;
        self.require_vacant_name(to)?;
        self.rename_class(before, to.table)
    }

    pub(super) fn rename_class(&self, before: Class, dest: &str) -> Result<(), Error> {
        let w = self.writer();
        let mut new = before.clone();
        new.relname = dest.into();
        if new.relkind != "S" {
            w.rename_row_type(&new)?;
        }
        w.change(Some(&before), Some(&new))
    }
}
