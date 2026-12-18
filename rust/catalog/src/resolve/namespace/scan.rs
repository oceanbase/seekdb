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
    pub hidden_key: Option<catalog_types::Column>,
    pub primary_key: Option<u64>,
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
        let version = self.revision()?;
        let cached = if self.is_system() {
            Some(self.open()?)
        } else if self.is_partitioned_table() {
            None
        } else if self.class.relkind == "f" {
            return Err(reader.missing_foreign_handler(self.class.oid)?);
        } else if self.class.relkind != "r" && !self.is_materialized_view() {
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
        let mut hidden_key = None;
        let (columns, slots, primary_key, virtuals, root) = if let Some(table) = cached {
            let table = table.in_schema(self.name.schema);
            let codec = table.codec();
            let slots = codec.columns().iter().map(|c| c.id).collect();
            if !descendants {
                // Catalog heaps use a different starting column ID but the
                // hidden primary key can still locate joined DELETE targets.
                hidden_key = codec.columns().first().filter(|c|
                    (c.id == 1 || self.is_system()) && c.visibility == ColumnVisibility::Hidden).cloned();
            }
            let primary = codec.columns()[codec.primary_slot()].id;
            (
                table.metadata(),
                slots,
                primary,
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
                has_triggers: false,
                columns: Vec::new(),
            };
            let mut slots = Vec::new();
            let mut primary = None;
            for column in &schema.columns {
                if !column.lifetime.contains(schema.generation) {
                    continue;
                }
                let c = RowCodec::column_metadata(&column.definition)
                    .map_err(|_| Error::InvalidCatalog)?;
                if column.definition.key_position == 1 {
                    primary = Some(c.id);
                }
                slots.push(c.id);
                if c.visibility != ColumnVisibility::Hidden {
                    columns.columns.push(c);
                } else if !descendants && slots.len() == 1 && c.id == 1 {
                    hidden_key = Some(c);
                }
            }
            (
                columns,
                slots,
                primary.ok_or(Error::InvalidCatalog)?,
                virtuals,
                Root::Columns(Box::new((self.class, schema, self.name.schema.to_owned()))),
            )
        };
        Ok(ScanDefinition {
            columns,
            slots,
            virtuals,
            hidden_key,
            primary_key: (!descendants).then_some(primary_key),
            source: ScanSource {
                root,
                descendants,
                db: reader.db,
                version: reader.snapshot.version(),
            },
        })
    }
}

impl ScanSource {
    pub fn is_partitioned(&self) -> bool {
        matches!(&self.root, Root::Columns(data) if data.0.relkind == "p")
    }

    pub fn open(
        self,
        resolver: Resolver<'_, '_>,
        only: bool,
        equal: &[(&query::Expr, crate::partition::Datum)],
        virtuals: query::VirtualColumns,
    ) -> Result<Relation> {
        let reader = resolver.reader;
        if self.db != reader.db || self.version != reader.snapshot.version() {
            return Err(Error::Transaction(error::transaction::Failure::StaleSchema));
        }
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
            // without a CTID slot. Restrict the family to its root.
            let mut root = root;
            root.family = Some(vec![root.clone()].into());
            Ok(root)
        } else {
            reader.with_descendants(root)
        }
    }
}
