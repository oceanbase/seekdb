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

//! Bind the root on the locked snapshot. Keep a cache hit, or carry the
//! column history forward so planning never has to read pg_attribute twice.
use super::*;
use crate::relation::Defaults;
use catalog_types::{ColumnVisibility, Table as Columns};
use row_store::RowCodec;

pub struct ScanDefinition {
    pub columns: Columns,
    pub slots: Vec<u64>,
    // Physical slots need descriptors even when they are excluded from
    // the binding schema (heap keys and private catalog fields).
    pub hidden_columns: Vec<catalog_types::Column>,
    pub primary_key: Option<u64>,
    pub row_key: Vec<u64>,
    /// The slot is usable in SQL only when every physical source has a RowID.
    pub has_rowid: bool,
    pub virtuals: query::VirtualColumns,
    pub source: ScanSource,
}

pub struct ScanSource {
    root: Root,
    descendants: bool,
    db: DatabaseId,
    version: u64,
}

enum Root {
    Cached(Relation),
    Columns(Box<(Class, VersionedColumns, String)>),
}

impl ResolvedRelation<'_, '_> {
    pub fn scan_definition(self) -> Result<ScanDefinition> {
        let reader = self.reader;
        let descendants = self.has_ordinary_children()?;
        let family = descendants || self.is_partitioned_table();
        let family_rowid = family && reader.family_has_rowid(&self.class)?;
        let version = self.revision()?;
        let cached = if self.is_system() {
            Some(self.open()?)
        } else if self.is_partitioned_table() {
            None
        } else if self.class.relkind == "f" {
            return Err(reader.missing_foreign_handler(self.class.oid)?);
        } else if self.class.relkind != "r" {
            return Err(Error::WrongObjectType);
        } else if let Some(cache) = reader.cache {
            cache.lookup::<Relation>(
                reader.snapshot,
                Class::DEF.tablet(reader.db),
                &row_store::key(i64::from(self.oid())),
            )?
        } else {
            None
        };
        let mut hidden_columns = Vec::new();
        let (columns, slots, primary_key, row_key, virtuals, root) = if let Some(table) = cached {
            let table = table.in_schema(self.name.schema);
            let codec = table.codec();
            let slots = codec.columns().iter().map(|c| c.id).collect();
            hidden_columns.extend(codec.columns().iter()
                .filter(|c| c.visibility == ColumnVisibility::Hidden).cloned());
            let primary = codec.compact_primary().then(|| codec.columns()[codec.primary_slot()].id);
            (
                table.metadata(),
                slots,
                primary,
                codec.primary_slots().iter().map(|&s| codec.columns()[s].id).collect(),
                table.virtual_columns().clone(),
                Root::Cached(table),
            )
        } else {
            let schema = reader.column_schema(&self.class)?;
            let (_, virtuals) = Defaults::load_columns(self.oid(), &schema, reader, true)?;
            let mut columns = Columns {
                id: self.oid(),
                schema: self.name.schema.as_bytes().to_vec(),
                version,
                columns: Vec::new(),
            };
            let mut slots = Vec::new();
            let mut keys = Vec::new();
            for column in &schema.columns {
                if !column.lifetime.contains(schema.generation) {
                    continue;
                }
                let c = RowCodec::column_metadata(&column.definition)
                    .map_err(|_| Error::InvalidCatalog)?;
                if column.definition.key_position > 0 {
                    keys.push((column.definition.key_position, c.id, c.column_type.sql_type.base_type().is_signed_integer()));
                }
                slots.push(c.id);
                if c.visibility != ColumnVisibility::Hidden {
                    columns.columns.push(c);
                } else {
                    hidden_columns.push(c);
                }
            }
            keys.sort_unstable_by_key(|key| key.0);
            if keys.is_empty() || keys.iter().enumerate().any(|(i, key)| key.0 != (i + 1) as i64) {
                return Err(Error::InvalidCatalog);
            }
            (
                columns,
                slots,
                (keys.len() == 1 && keys[0].2).then_some(keys[0].1),
                keys.into_iter().map(|(_, id, _)| id).collect::<Vec<_>>(),
                virtuals,
                Root::Columns(Box::new((self.class, schema, self.name.schema.to_owned()))),
            )
        };
        let has_rowid = if family {
            family_rowid
        } else {
            columns.id >= Oid(crate::FIRST) && hidden_columns.iter().any(|c| c.id == crate::ROWID_COLUMN)
        };
        Ok(ScanDefinition {
            has_rowid,
            columns,
            slots,
            virtuals,
            hidden_columns,
            primary_key: primary_key.filter(|_| !family),
            row_key: if descendants { Vec::new() } else { row_key },
            source: ScanSource {
                root,
                descendants,
                db: reader.db,
                version: reader.snapshot.version(),
            },
        })
    }
}

impl Reader<'_> {
    pub(crate) fn family_has_rowid(self, root: &Class) -> Result<bool> {
        if !matches!(root.relkind.as_str(), "r" | "p") || root.oid < Oid(crate::FIRST) {
            return Ok(false);
        }
        if root.relkind != "p" && root.relhassubclass == 0 {
            return Ok(self.get::<Attribute>(Attribute::key_for(root.oid, crate::ROWID_ATTRIBUTE))?.is_some());
        }
        let mut pending = vec![root.clone()];
        let mut seen = std::collections::BTreeSet::new();
        let mut physical = false;
        while let Some(class) = pending.pop() {
            if !seen.insert(class.oid) { continue; }
            if class.relkind != "p" {
                if self.get::<Attribute>(Attribute::key_for(class.oid, crate::ROWID_ATTRIBUTE))?.is_none() {
                    return Ok(false);
                }
                physical = true;
            }
            if class.relkind == "p" || class.relhassubclass != 0 {
                for link in self.children::<Inheritance>(Oid(2187), class.oid)? {
                    pending.push(self.require::<Class>(link.inhrelid)?);
                }
            }
        }
        // Removing the last leaf should leave stored views over a heap
        // partition tree valid. A declared clustered key precludes a locator.
        Ok(physical || (root.relkind == "p" && !self.index_entries(root.oid)?.iter()
            .any(|index| index.indisprimary != 0 && index.indimmediate != 0)))
    }
}

impl ScanSource {
    /// True only when no child, partition, or secondary index can compete
    /// with the base scan. Never open the relation just to enumerate paths.
    pub fn base_only(&self) -> bool {
        !self.descendants && match &self.root {
            Root::Cached(table) => table.indexes().is_empty() && !table.is_partitioned(),
            Root::Columns(data) => data.0.relkind == "r" && data.0.relhasindex == 0,
        }
    }

    pub fn is_partitioned(&self) -> bool {
        matches!(&self.root, Root::Columns(data) if data.0.relkind == "p")
    }

    fn check_snapshot(&self, resolver: Resolver<'_, '_>) -> Result<()> {
        let reader = resolver.reader;
        if self.db != reader.db || self.version != reader.snapshot.version() {
            return Err(Error::Transaction(error::transaction::Failure::StaleSchema));
        }
        Ok(())
    }

    /// Borrow metadata for a bounded index sample without preparing an
    /// execution scan. Partition pruning must wait for the actual parameters.
    pub fn sample_relation(&self, resolver: Resolver<'_, '_>) -> Result<Option<Relation>> {
        self.check_snapshot(resolver)?;
        if self.descendants {
            return Ok(None);
        }
        let reader = resolver.reader;
        match &self.root {
            Root::Cached(table) => Ok(Some(table.clone())),
            Root::Columns(data) => {
                let (class, schema, namespace) = data.as_ref();
                if class.relkind != "r" {
                    return Ok(None);
                }
                Ok(Some(reader
                    .cached_relation(class, || reader.open_with_columns(class, schema.clone()))?
                    .in_schema(namespace)))
            }
        }
    }

    pub fn open(
        self,
        resolver: Resolver<'_, '_>,
        only: bool,
        equal: &[(&query::Expr, crate::partition::Datum)],
        virtuals: query::VirtualColumns,
    ) -> Result<Relation> {
        self.check_snapshot(resolver)?;
        let reader = resolver.reader;
        let root = match self.root {
            Root::Cached(table) => table,
            Root::Columns(data) => {
                let (class, schema, namespace) = *data;
                if class.relkind == "p" {
                    return Ok(reader
                        .open_partition_scan(&class, schema, only, equal, virtuals)?
                        .in_schema(&namespace));
                }
                reader
                    .cached_relation(&class, || reader.open_with_columns(&class, schema))?
                    .in_schema(&namespace)
            }
        };
        if !self.descendants {
            Ok(root)
        } else if only {
            // ONLY still has the inherited layout chosen at bind time,
            // with no common physical key. Restrict the family to its root.
            let mut root = root;
            root.family = Some(vec![root.clone()].into());
            Ok(root)
        } else {
            reader.with_descendants(root)
        }
    }
}
