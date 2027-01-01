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

/// Extra information required when reconciling a locked table definition.
pub enum TableChange<'a> {
    Storage,
    Truncate,
    Columns {
        not_null: &'a [NotNullName],
        primary_name: Option<&'a str>,
        primary_include: &'a [Vec<u8>],
    },
    Index {
        constraint: bool,
    },
}

/// Storage effects required by the same transaction as the catalog edits.
#[derive(Default)]
pub struct PersistenceChange {
    pub table: Option<(TabletId, std::num::NonZeroU64)>,
}

impl CatalogEdit<'_> {
    pub fn stage_persistence(
        &self,
        name: TableName<'_>,
        unlogged: bool,
        original_columns: Option<i64>,
    ) -> Result<PersistenceChange, Error> {
        let unsupported = |kind| Error::UnsupportedAlter {
            action: if unlogged {
                "SET UNLOGGED"
            } else {
                "SET LOGGED"
            },
            relation: name.table.into(),
            kind,
        };
        let w = self.writer();
        let class = self.persistence_target(name)?;
        // PostgreSQL accepts ALTER TABLE on a sequence as well.
        if class.relkind == "S" {
            return self.sequence_persistence(class, unlogged);
        }
        let before = self.lock_definition(
            name,
            &["r", "p", "i", "v"],
            catalog_storage::ObjectLockMode::AccessExclusive,
        )?;
        match before.relkind.as_str() {
            "p" => return Err(unsupported("partitioned tables")),
            "i" => return Err(unsupported("indexes")),
            "v" => return Err(unsupported("views")),
            _ => {}
        }
        let persistence = if unlogged { "u" } else { "p" };
        if before.relpersistence == persistence {
            return Ok(PersistenceChange::default());
        }
        self.check_foreign_persistence(&before, unlogged)?;
        self.change_owned_persistence(
            before.oid, persistence, original_columns.unwrap_or(before.relnatts),
        )?;
        let table = self.publish_table_revision(&before, persistence)?;
        for entry in w.read.children::<IndexEntry>(Oid(2678), class.oid)? {
            let old = w.read.require::<Class>(entry.indexrelid)?;
            let index = Class {
                relpersistence: persistence.into(),
                ..old.clone()
            };
            w.change(Some(&old), Some(&index))?;
        }
        Ok(PersistenceChange { table: Some(table) })
    }

    pub(super) fn persistence_target(&self, name: TableName<'_>) -> Result<Class, Error> {
        let read = self.writer().read;
        let ns = read.namespace(name.schema)?.ok_or(Error::SchemaNotFound)?;
        let class = read.class(name.table, ns)?.ok_or(Error::TableNotFound)?;
        if class.relpersistence == "t" {
            return Err(Error::TemporaryPersistence {
                kind: if class.relkind == "S" { "sequence" } else { "table" },
                name: class.relname,
            });
        }
        Ok(class)
    }

    pub(super) fn publish_table_revision(
        &self,
        before: &Class,
        persistence: &str,
    ) -> Result<(TabletId, std::num::NonZeroU64), Error> {
        let w = self.writer();
        let mut class = before.clone();
        class._revision = before._revision.checked_add(1).ok_or(Error::IdExhausted)?;
        class.relpersistence = persistence.into();
        w.sync_toast_owner(&class)?;
        w.change(Some(before), Some(&class))?;
        let revision =
            std::num::NonZeroU64::new(class._revision.try_into()?).ok_or(Error::InvalidCatalog)?;
        Ok((class.root(w.read.db)?, revision))
    }

    pub fn stage_table(&self, edit: TableEdit, change: TableChange<'_>) -> Result<(), Error> {
        let (unique_constraint, primary_name, primary_include) = match change {
            TableChange::Storage | TableChange::Truncate => (false, None, &[][..]),
            TableChange::Columns { primary_name, primary_include, .. } => (true, primary_name, primary_include),
            TableChange::Index { constraint } => (constraint, None, &[][..]),
        };
        let table = &edit.table;
        let w = self.writer();
        let before = w.layout_base(&edit.before)?;
        let mut class = before.clone();
        if matches!(change, TableChange::Truncate) {
            class.relpages = 0;
            class.reltuples = (-1.0f32).into();
            class._ranges.clear();
        }
        if matches!(change, TableChange::Columns { .. }) {
            self.validate_and_lock_columns(Some(&class), &table.schema)?;
        }
        class.relfilenode = w.read.db.local_tablet(table.tablet)?;
        class._revision = table.revision.get().try_into()?;
        class._index_revisions = table.index_revisions.try_into()?;
        class._generation = table.schema.generation.into();
        class.relnatts = table
            .schema
            .columns
            .iter()
            .filter(|c| c.definition.visible)
            .count()
            .try_into()?;
        let mut existing = Vec::new();
        let mut primary = false;
        let declared = table.schema.primary_key().is_some();
        for idx in w.read.index_entries(class.oid)? {
            // Deletions have already been staged by the dependency plan.
            let secondary = table.indexes.iter().find(|i| i.oid == idx.indexrelid);
            let old = w.read.require::<Class>(idx.indexrelid)?;
            // USING INDEX keeps the catalog OID. Its constraint and shared
            // root are published together by adopt_constraint_index.
            let clustered = idx.is_clustered_key(&old) || table.primary_index_oid == Some(idx.indexrelid);
            if clustered && !declared {
                continue;
            }
            if !clustered && secondary.is_none() {
                continue;
            }
            if idx.is_tuple() {
                if let Some(index) = secondary {
                    w.refresh_index_attributes(&idx, &index.parts, &table.schema)?;
                } else if clustered {
                    let parts = w.read.index_parts(&idx)?.parts;
                    w.refresh_index_attributes(&idx, &parts, &table.schema)?;
                }
            } else if let Some(column) = table.schema.columns.iter().find(|c| {
                c.lifetime.dropped.is_none() && c.definition.storage.id == idx._column as u64
            }) {
                let old = w
                    .read
                    .require::<Attribute>((i64::from(idx.indexrelid) << 16) | 1)?;
                let new =
                    Attribute::new(idx.indexrelid, 1, column)?.into_index(idx.indexrelid, 1)?;
                if old != new {
                    w.refresh_index_classes(&idx, std::slice::from_ref(&new), &[])?;
                    w.change(Some(&old), Some(&new))?;
                }
            }
            if clustered && declared {
                // A clustered index has no private filenode. Record its
                // rebuild independently of secondary swaps and TRUNCATE.
                if table.primary_index_oid == Some(idx.indexrelid) && table.primary_rebuilds > old._index_revisions {
                    let mut next = old.clone();
                    next._revision = next._revision.checked_add(1).ok_or(Error::IdExhausted)?;
                    next._index_revisions = table.primary_rebuilds;
                    w.change(Some(&old), Some(&next))?;
                }
                primary = true;
                continue;
            }
            if let Some(index) = secondary {
                let mut new = old.clone();
                new.relfilenode = w.read.db.local_tablet(index.tablet)?;
                w.change(Some(&old), Some(&new))?;
                existing.push(index.oid);
            }
        }
        for index in &table.indexes {
            let name = std::str::from_utf8(&index.name).map_err(|_| Error::InvalidCatalog)?;
            if existing.contains(&index.oid) {
                continue;
            }
            if w.read.class(name, class.relnamespace)?.is_some() {
                return Err(Error::IndexExists);
            }
            if !index.parts.is_empty() && !unique_constraint {
                if let crate::IndexAccess::GinTrigram(id) = index.access {
                    self.lock_operator_class(id, catalog_storage::ObjectLockMode::AccessShare)?;
                }
                let references = w.insert_tuple_index(&class, index, name)?;
                self.lock_references(&references)?;
                continue;
            }
            w.insert_column_index(&class, &table.schema, index, unique_constraint)?;
        }
        if declared && !primary {
            let inherited = class.relispartition != 0 && (edit.inherited ||
                w.read.index_entries(w.read.partition_link(class.oid)?.inhparent)?
                    .iter().any(|idx| idx.indisprimary != 0));
            w.add_primary(&class, &table.schema, primary_name, primary_include, inherited)?;
        }
        if let TableChange::Columns { not_null, .. } = change {
            if edit.inherited && class.relispartition != 0 {
                w.reconcile_requirements(edit.before.oid, edit.table.schema(), not_null, inheritance::Membership::Alter)?;
            }
            self.alter_attributes(&class, &table.schema, not_null, edit.inherited)?;
        }
        class.relhasindex = (declared || !table.indexes.is_empty()).into();
        if table.indexes.iter().any(|i| i.timing != crate::ConstraintTiming::Immediate) {
            class.relhastriggers = 1;
        }
        let rewrite = class.relfilenode != before.relfilenode;
        if rewrite || matches!(change, TableChange::Columns { .. }) {
            w.reconcile_toast(&mut class, &table.schema, rewrite)?;
        }
        w.change(Some(&before), Some(&class))
    }
}

impl Writer<'_> {
    /// The dependency closure may already have removed checks or indexes
    /// from a locked relation. Publish the new layout over those edits.
    pub(super) fn layout_base(self, locked: &Class) -> Result<Class, Error> {
        if locked.relchecks == 0 && locked.relkind != "p" {
            return Ok(locked.clone());
        }
        self.read.require::<Class>(locked.oid)
    }
}
