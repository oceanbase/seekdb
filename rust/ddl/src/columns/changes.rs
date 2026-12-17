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

//! Column layout transitions. Bind USING against the locked source layout,
//! then validate the target default independently of the conversion.

use super::Alteration;
use catalog_types::column_history::{
    ColumnDefinition, CompressionMethod, Identity, SequenceChanges, StorageStrategy,
};
use catalog_types::native_table::{ColumnLifetime, VersionedColumn, VersionedColumns};
use sql_types::SqlType;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Conversion {
    Preserve,
    Pending,
    Bound,
}

/// Composite attributes use the same representation as table columns.
pub fn retype_column(column: &mut VersionedColumn, next: ColumnDefinition) -> bool {
    apply_type(column, next, false)
}

fn apply_type(column: &mut VersionedColumn, next: ColumnDefinition, preserve: bool) -> bool {
    let old = &mut column.definition;
    if old.data_type == next.data_type && old.sql_type == next.sql_type && old.size == next.size {
        return false;
    }
    if !preserve {
        column.lifetime.added = 0;
        old.storage.original_default.clear();
        old.storage.has_original_default = false;
    }
    old.identity = next.identity;
    old.storage_strategy = None;
    old.compression = None;
    old.data_type = next.data_type;
    old.sql_type = next.sql_type;
    old.size = next.size;
    old.storage.scale = next.storage.scale;
    old.storage.precision = next.storage.precision;
    true
}

impl<'a> Alteration<'a> {
    pub fn column(&self, name: &[u8]) -> Option<&ColumnDefinition> {
        self.schema
            .columns
            .iter()
            .find(|c| {
                c.definition.visible
                    && c.lifetime.contains(self.schema.generation)
                    && c.definition.name == name
            })
            .map(|c| &c.definition)
    }

    pub fn changes_type(&self, id: u64) -> bool {
        self.type_changes.contains_key(&id)
    }

    pub(super) fn preserves_storage(&self, id: u64) -> bool {
        self.type_changes.get(&id) == Some(&Conversion::Preserve)
    }

    pub fn alter_type(
        &mut self,
        id: u64,
        next: ColumnDefinition,
        explicit: bool,
    ) -> error::Result<()> {
        let column = self
            .schema
            .columns
            .iter_mut()
            .find(|c| c.definition.storage.id == id && c.lifetime.contains(self.schema.generation))
            .ok_or(catalog::Error::InvalidCatalog)?;
        let old = &column.definition;
        let preserve = !explicit
            && !old.generated
            && next
                .sql_type
                .as_ref()
                .zip(old.sql_type.as_ref())
                .is_some_and(|(new, old)| new.widens_varchar(old));
        let conversion = if preserve {
            Conversion::Preserve
        } else {
            Conversion::Pending
        };
        if self.type_changes.insert(id, conversion).is_some() {
            return Err(catalog::Error::InvalidCatalog.into());
        }
        self.layout_changed |= apply_type(column, next, preserve);
        Ok(())
    }

    pub fn bind_conversion(
        &mut self,
        source: &VersionedColumns,
        id: u64,
        generation: impl FnOnce(&ColumnDefinition, SqlType) -> error::Result<Vec<u8>>,
        bind: impl FnOnce(&ColumnDefinition, &SqlType) -> error::Result<query::Expr>,
        default: impl FnOnce(&ColumnDefinition, SqlType) -> error::Result<Vec<u8>>,
        compile: impl FnOnce(
            query::Expr,
            &ColumnDefinition,
        ) -> error::Result<row_store::RowTransform<'a>>,
    ) -> error::Result<()> {
        let state = self
            .type_changes
            .get_mut(&id)
            .ok_or(catalog::Error::InvalidCatalog)?;
        match state {
            Conversion::Preserve => return Ok(()),
            Conversion::Bound => return Err(catalog::Error::InvalidCatalog.into()),
            Conversion::Pending => {}
        }
        let old = &source
            .columns
            .iter()
            .find(|c| c.definition.storage.id == id)
            .ok_or(catalog::Error::InvalidCatalog)?
            .definition;
        let new = &mut self
            .schema
            .columns
            .iter_mut()
            .find(|c| c.definition.storage.id == id && c.lifetime.contains(self.schema.generation))
            .ok_or(catalog::Error::InvalidCatalog)?
            .definition;
        let ty = new.sql_type.clone().ok_or(catalog::Error::InvalidCatalog)?;
        let changed = old.sql_type != new.sql_type;
        if new.generated && changed {
            new.storage.current_default = generation(new, ty.clone())?;
            self.regenerated.insert(id);
        }
        if !new.generated || !new.storage.virtual_only {
            let expr = bind(new, &ty)?;
            if !new.generated
                && new.storage.has_current_default
                && changed
                && old.storage.current_default == new.storage.current_default
            {
                new.storage.current_default = default(old, ty.clone())?;
            }
            if !matches!(&expr, query::Expr::Column(query::ColumnRef::Column(v))
                if v.identity == query::ColumnIdentity::Catalog(query::CatalogColumnId(id)) && v.column_type.sql_type == ty)
            {
                self.transforms.insert(id, compile(expr, new)?);
            }
        }
        *state = Conversion::Bound;
        Ok(())
    }
}

pub fn append_column(
    schema: &mut catalog_types::native_table::VersionedColumns,
    mut column: catalog_types::column_history::ColumnDefinition,
    generation: u32,
) -> error::Result<u64> {
    column.id = schema
        .columns
        .last()
        .map_or(0, |c| c.definition.id)
        .checked_add(1)
        .ok_or(catalog::Error::IdExhausted)?
        .max(catalog_types::change::FIRST_USER_COLUMN_ID);
    let id = column.id as u64;
    column.storage.id = id;
    schema.columns.push(VersionedColumn {
        definition: column,
        lifetime: ColumnLifetime {
            added: generation,
            dropped: None,
        },
    });
    Ok(id)
}

/// The sequence, constraints and per-row expression belong to the same
/// addition. Only DDL knows the final SQL attribute number and storage ID.
pub struct ColumnAddition<'a> {
    pub column: ColumnDefinition,
    pub primary_name: Option<String>,
    pub indexes: Vec<catalog::InlineIndex>,
    pub not_null: Vec<catalog_types::change::NotNullName>,
    pub sequence: Option<catalog::Oid>,
    pub per_row: Option<row_store::RowTransform<'a>>,
}

impl<'a> Alteration<'a> {
    pub fn add_column(&mut self, addition: ColumnAddition<'a>) -> error::Result<()> {
        let ColumnAddition {
            column,
            primary_name,
            indexes,
            not_null,
            sequence,
            per_row,
        } = addition;
        let added = if column.key_position != 0 {
            self.replace_row_id(primary_name.as_deref())?;
            0
        } else {
            self.schema.generation
        };
        let identity = column.identity.is_some();
        let id = append_column(&mut self.schema, column, added)?;
        if let Some(sequence) = sequence {
            // Dropped SQL attributes still occupy their original numbers.
            let attnum = self
                .schema
                .columns
                .iter()
                .filter(|c| c.definition.visible)
                .count();
            self.serials.push((sequence, attnum as i64));
        }
        if identity {
            self.identity_backfill.insert(id);
        }
        if let Some(program) = per_row {
            self.transforms.insert(id, program);
        }
        self.not_null.extend(not_null);
        self.unique.extend(indexes);
        self.layout_changed = true;
        Ok(())
    }

    fn live_column(&mut self, id: u64) -> error::Result<&mut VersionedColumn> {
        let generation = self.schema.generation;
        self.schema
            .columns
            .iter_mut()
            .find(|c| c.definition.storage.id == id && c.lifetime.contains(generation))
            .ok_or_else(|| catalog::Error::InvalidCatalog.into())
    }

    pub fn drop_column(&mut self, id: u64, behavior: catalog::DropBehavior) -> error::Result<()> {
        let generation = self.schema.generation;
        let column = self.live_column(id)?;
        column.lifetime.dropped = Some(generation);
        if column.definition.key_position != 0 {
            self.schema
                .use_row_id()
                .map_err(|_| catalog::Error::InvalidCatalog)?;
        }
        if behavior == catalog::DropBehavior::Cascade {
            self.cascade.insert(id);
        }
        self.layout_changed = true;
        Ok(())
    }

    pub fn add_index(&mut self, mut index: catalog::InlineIndex, only: bool) {
        index.only = only;
        self.unique.push(index);
    }

    pub fn primary_key(
        &mut self,
        relation: &str,
        name: &[u8],
        constraint: Option<&str>,
        secondary: impl FnOnce() -> catalog::InlineIndex,
    ) -> error::Result<()> {
        // A non-native primary key keeps the hidden locator.
        if self
            .column(name)
            .is_some_and(|c| !c.data_type.supports_native_index_key())
        {
            self.unique.push(secondary());
            self.layout_changed = true;
            return Ok(());
        }
        self.replace_row_id(constraint)?;
        let id = self
            .column(name)
            .ok_or_else(|| {
                catalog::Error::UnknownAttribute(
                    String::from_utf8_lossy(name).into_owned(),
                    relation.into(),
                )
            })?
            .storage
            .id;
        let column = self.live_column(id)?;
        column.definition.key_position = 1;
        column.definition.nullable = false;
        column.lifetime.added = 0;
        self.layout_changed = true;
        Ok(())
    }
}

/// Bound inputs for operations on an existing column. They cannot replace
/// the column ID, lifetime, name or historical missing value.
pub enum AttributeChange {
    Identity {
        definition: Option<Identity>,
        sequence: Option<SequenceChanges>,
    },
    Default(Option<Vec<u8>>),
    Generation {
        replace: bool,
    },
    Compression(Option<CompressionMethod>),
    Storage(Option<StorageStrategy>),
    NotNull(bool),
}

impl Alteration<'_> {
    pub fn alter_attribute(&mut self, id: u64, change: AttributeChange) -> error::Result<()> {
        use AttributeChange::*;
        let column = &mut self.live_column(id)?.definition;
        match change {
            Compression(method) => column.compression = method,
            Storage(strategy) => column.storage_strategy = strategy,
            NotNull(enabled) => {
                if !enabled && (column.identity.is_some() || column.key_position != 0) {
                    return Err(catalog::Error::RequiredByPrimaryKey.into());
                }
                column.nullable = !enabled;
            }
            Identity {
                definition,
                sequence,
            } => {
                column.identity = definition.map(Box::new);
                if let Some(delta) = sequence {
                    let oid = definition
                        .map(|v| v.sequence)
                        .filter(|oid| *oid != catalog::Oid::INVALID)
                        .ok_or(catalog::Error::InvalidCatalog)?;
                    self.identity_changes.entry(oid).or_default().push(delta);
                }
            }
            Default(value) => {
                column.storage.has_current_default = value.is_some();
                column.storage.current_default_is_expression = value.is_some();
                column.storage.current_default = value.unwrap_or_default();
            }
            Generation { replace } => {
                // The final expression is bound after all edits have supplied
                // their column identities. Remove the old encoded expression now.
                column.generated = false;
                column.storage.has_current_default = false;
                column.storage.current_default_is_expression = false;
                column.storage.current_default.clear();
                if replace {
                    self.regenerated.insert(id);
                }
            }
        }
        self.layout_changed = true;
        Ok(())
    }
}
