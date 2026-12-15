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
    Columns { not_null: &'a [NotNullName] },
    Index { constraint: bool },
    Rewrite { primary_name: Option<&'a str> },
}

impl CatalogEdit<'_> {
    pub fn stage_table(&self, edit: TableEdit, change: TableChange<'_>) -> Result<(), Error> {
        let (unique_constraint, primary_name, not_null) = match change {
            TableChange::Storage => (false, None, &[][..]),
            TableChange::Columns { not_null } => (false, None, not_null),
            TableChange::Index { constraint } => (constraint, None, &[][..]),
            TableChange::Rewrite { primary_name } => (false, primary_name, &[][..]),
        };
        let table = &edit.table;
        let w = self.writer();
        let mut class = edit.before.clone();
        class.relfilenode = w.read.db.local_tablet(table.tablet)?;
        class._revision = table.revision.get().try_into()?;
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
        for idx in w.read.children::<IndexEntry>(Oid(2678), class.oid)? {
            // Deletions have already been staged by the dependency plan.
            if idx.indisprimary != 0 && !declared {
                continue;
            }
            let secondary = table.indexes.iter().find(|i| i.oid == idx.indexrelid);
            if idx.indisprimary == 0 && secondary.is_none() {
                continue;
            }
            if let Some(column) = table.schema.columns.iter().find(|c| {
                c.lifetime.dropped.is_none() && c.definition.storage.id == idx._column as u64
            }) {
                let old = w
                    .read
                    .require::<Attribute>((i64::from(idx.indexrelid) << 16) | 1)?;
                let mut new = Attribute::new(idx.indexrelid, 1, column)?;
                new.atthasdef = 0;
                if old != new {
                    w.change(Some(&old), Some(&new))?;
                }
            }
            if idx.indisprimary != 0 {
                primary = true;
                continue;
            }
            let old = w.read.require::<Class>(idx.indexrelid)?;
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
            let (n, column) = table
                .schema
                .columns
                .iter()
                .filter(|c| c.definition.visible)
                .enumerate()
                .find(|(_, c)| c.definition.storage.id == index.column)
                .ok_or(Error::InvalidCatalog)?;
            w.add_index(
                &class,
                Class::relation(
                    index.oid,
                    name,
                    class.relnamespace,
                    w.read.db.local_tablet(index.tablet)?,
                    "i",
                    Oid::INVALID,
                    1,
                ),
                if unique_constraint {
                    IndexRole::Constraint
                } else if index.unique {
                    IndexRole::Unique
                } else {
                    IndexRole::Ordinary
                },
                n + 1,
                column,
            )?;
        }
        if declared && !primary {
            w.add_primary(&class, &table.schema, primary_name)?;
        }
        class.relhasindex = (declared || !table.indexes.is_empty()).into();
        w.attributes(
            self.catalog.resolver(self.snapshot),
            &class,
            &table.schema,
            not_null,
        )?;
        w.change(Some(&edit.before), Some(&class))
    }
}
