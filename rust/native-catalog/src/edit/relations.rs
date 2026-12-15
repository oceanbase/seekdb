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

use super::CatalogEdit;
use crate::relation::{DefinitionKind, Index, Table, role_key};
use crate::{Error, TABLET, TableName, has_database};
use catalog_metadata::native_table::VersionedColumns;
use engine::TabletId;
use std::{num::NonZeroU64, sync::Arc};

impl CatalogEdit<'_> {
    pub fn stage_definition(
        &self,
        kind: DefinitionKind,
        name: TableName<'_>,
        definition: Option<&[u8]>,
        replace: bool,
    ) -> Result<(), Error> {
        let catalog = self
            .catalog
            .engine
            .read(TABLET, self.snapshot, None)
            .map_err(Error::Tablet)?;
        if !has_database(&catalog, name.database)? {
            return Err(Error::DatabaseNotFound);
        }
        let key = kind.key(name)?;
        let current = catalog
            .get_many(&[&key])
            .map_err(Error::Tablet)?
            .pop()
            .flatten();
        match (current, definition) {
            (None, Some(source)) => {
                let value = [kind.prefix(), source].concat();
                self.stage_record(&key, None, Some(&value))
            }
            (Some(row), Some(source)) if replace && row.value.starts_with(kind.prefix()) => {
                let value = [kind.prefix(), source].concat();
                self.stage_record(&key, Some(&row.value), Some(&value))
            }
            (Some(_), Some(_)) => Err(Error::TableExists),
            (Some(row), None) if row.value.starts_with(kind.prefix()) => {
                self.stage_record(&key, Some(&row.value), None)
            }
            _ => Err(Error::TableNotFound),
        }
    }

    /// Returns false for a duplicate create or a missing role on drop.
    pub fn stage_role(&self, name: &str, create: Option<bool>) -> Result<bool, Error> {
        let existing = self.catalog.role_login(self.snapshot, name)?;
        if existing.is_some() == create.is_some() {
            return Ok(false);
        }
        let before = existing.map(|login| [u8::from(login)]);
        let after = create.map(|login| [u8::from(login)]);
        self.stage_record(
            &role_key(name)?,
            before.as_ref().map(<[_; 1]>::as_slice),
            after.as_ref().map(<[_; 1]>::as_slice),
        )?;
        Ok(true)
    }

    pub fn stage_create_relation(
        &self,
        name: TableName<'_>,
        tablets: &[TabletId],
        schema: Option<&VersionedColumns>,
        definition: &[u8],
        original: Option<&[u8]>,
    ) -> Result<(), Error> {
        let (&tablet, additional) = tablets.split_first().ok_or(Error::InvalidCatalog)?;
        let table = Table {
            schema: schema
                .map(|s| s.encode())
                .transpose()
                .map_err(|_| Error::InvalidCatalog)?
                .unwrap_or_default(),
            oid: self.stage_relation_oid()?,
            tablet,
            additional_tablets: additional.to_vec(),
            revision: NonZeroU64::MIN,
            definition: definition.to_vec(),
            postgres_definition: original.map(<[u8]>::to_vec),
            comment: None,
            indexes: Vec::new(),
        };
        self.stage_record(&name.key()?, None, Some(&table.encode()))
    }

    pub fn prepare_relation(&self, name: TableName<'_>) -> Result<RelationEdit, Error> {
        let before = self
            .catalog
            .relation_record(self.snapshot, name)?
            .filter(|v| !DefinitionKind::matches(v))
            .ok_or(Error::TableNotFound)?;
        Ok(RelationEdit {
            key: name.key()?,
            table: Table::decode(&before)?,
            before,
        })
    }

    pub fn stage_relation(&self, edit: RelationEdit) -> Result<(), Error> {
        self.stage_record(&edit.key, Some(&edit.before), Some(&edit.table.encode()))
    }

    pub fn stage_drop_relation(&self, edit: RelationEdit) -> Result<(), Error> {
        self.stage_record(&edit.key, Some(&edit.before), None)
    }
}

/// Preserve the exact prior record for conflict detection, even when it
/// was written with a different table encoding.
pub struct RelationEdit {
    key: Vec<u8>,
    before: Arc<[u8]>,
    table: Table,
}

impl RelationEdit {
    pub fn table(&self) -> &Table {
        &self.table
    }

    pub fn set_comment(&mut self, comment: Option<&str>) {
        self.table.comment = comment.map(str::to_owned);
    }

    pub fn set_index_statistics(
        &mut self,
        tablet: TabletId,
        column: u16,
        target: Option<u16>,
    ) -> Result<(), Error> {
        let index = self
            .table
            .indexes
            .iter_mut()
            .find(|index| index.tablet == tablet)
            .ok_or(Error::IndexNotFound)?;
        index.statistics.retain(|(number, _)| *number != column);
        if let Some(target) = target {
            index.statistics.push((column, target));
        }
        Ok(())
    }

    pub fn replace_tablets(&mut self, tablets: &[TabletId]) -> Result<(), Error> {
        let partitions = self.table.additional_tablets.len() + 1;
        if tablets.len() != self.table.tablets().count()
            || self
                .table
                .indexes
                .iter()
                .any(|i| i.additional_tablets.len() + 1 != partitions)
        {
            return Err(Error::InvalidCatalog);
        }
        self.table.revision = self.table.next_revision()?;
        self.table.tablet = tablets[0];
        self.table
            .additional_tablets
            .copy_from_slice(&tablets[1..partitions]);
        for (index, group) in self
            .table
            .indexes
            .iter_mut()
            .zip(tablets[partitions..].chunks_exact(partitions))
        {
            index.tablet = group[0];
            index.additional_tablets.copy_from_slice(&group[1..]);
        }
        Ok(())
    }

    pub fn drop_index(&mut self, name: &[u8]) -> Result<Index, Error> {
        let position = self
            .table
            .indexes
            .iter()
            .position(|i| i.name.eq_ignore_ascii_case(name))
            .ok_or(Error::IndexNotFound)?;
        self.table.revision = self.table.next_revision()?;
        Ok(self.table.indexes.remove(position))
    }

    fn require_revision(&self, expected: NonZeroU64) -> Result<(), Error> {
        if self.table.revision != expected {
            return Err(Error::Transaction(engine::TransactionError::StaleSchema));
        }
        Ok(())
    }

    pub fn revise(
        &mut self,
        expected: NonZeroU64,
        definition: &[u8],
        original: Option<&[u8]>,
    ) -> Result<(), Error> {
        self.require_revision(expected)?;
        self.table.revision = self.table.next_revision()?;
        self.table.definition = definition.to_vec();
        if let Some(original) = original {
            self.table.postgres_definition = Some(original.to_vec());
        }
        Ok(())
    }

    pub fn add_index(
        &mut self,
        expected: NonZeroU64,
        name: &[u8],
        column: u64,
        unique: bool,
        definition: &[u8],
        mut build: impl FnMut(TabletId, NonZeroU64) -> Result<TabletId, Error>,
    ) -> Result<(), Error> {
        self.require_revision(expected)?;
        if self
            .table
            .indexes
            .iter()
            .any(|i| i.name.eq_ignore_ascii_case(name))
        {
            return Err(Error::IndexExists);
        }
        let revision = self.table.next_revision()?;
        let tablet = build(self.table.tablet, revision)?;
        let additional_tablets = self
            .table
            .additional_tablets
            .iter()
            .map(|&id| build(id, revision))
            .collect::<Result<_, _>>()?;
        self.table.revision = revision;
        self.table.indexes.push(Index {
            tablet,
            additional_tablets,
            column,
            name: name.to_vec(),
            unique,
            definition: definition.to_vec(),
            statistics: Vec::new(),
        });
        Ok(())
    }
}

impl CatalogEdit<'_> {
    pub fn stage_rename_relation(
        &self,
        edit: RelationEdit,
        replacement: TableName<'_>,
    ) -> Result<(), Error> {
        self.stage_record(&edit.key, Some(&edit.before), None)?;
        self.stage_record(&replacement.key()?, None, Some(&edit.table.encode()))
    }
}

impl RelationEdit {
    pub fn advance_revision(&mut self) -> Result<(), Error> {
        self.table.revision = self.table.next_revision()?;
        Ok(())
    }

    pub fn clear_layout(&mut self) {
        self.table.schema.clear();
    }
}
