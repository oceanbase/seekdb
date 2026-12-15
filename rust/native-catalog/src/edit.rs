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

use std::{
    num::{NonZeroU32, NonZeroU64},
    ops::Bound::{Excluded, Included},
    sync::Arc,
};

use catalog_metadata::native_table::VersionedColumns;
use engine::{Mutation, ScanRange, Snapshot, TabletId, Transaction};

use super::{
    database_key, decode_oid_counter, has_database, table_prefix, Catalog, Error, Index,
    RelationId, Table, TableName, DATABASE_MARKER, DEFAULT_DATABASE, FIRST_USER_OID,
    LEGACY_OID_START, OID_COUNTER, TABLET,
};

mod relations;
pub use relations::RelationEdit;

impl<'storage> Catalog<'storage> {
    /// Stage catalog mutations in the caller's DDL transaction. The caller
    /// holds the tablet lifecycle lock from snapshot acquisition through commit.
    pub fn edit<'ddl>(&self, tx: &'ddl Transaction, snapshot: &'ddl Snapshot) -> CatalogEdit<'ddl>
    where
        'storage: 'ddl,
    {
        CatalogEdit {
            catalog: Catalog { engine: self.engine },
            tx,
            snapshot,
        }
    }
}

pub struct CatalogEdit<'a> {
    catalog: Catalog<'a>,
    tx: &'a Transaction,
    snapshot: &'a Snapshot,
}

pub struct DatabaseDrop {
    key: Vec<u8>,
    tables: Vec<(Vec<u8>, Arc<[u8]>)>,
    tablets: Vec<TabletId>,
}

impl DatabaseDrop {
    pub fn tablets(&self) -> &[TabletId] {
        &self.tablets
    }
}

pub struct TableEdit {
    key: Vec<u8>,
    before: Vec<u8>,
    table: Table,
}

impl TableEdit {
    pub fn table(&self) -> &Table {
        &self.table
    }

    pub fn require_identity(&self, expected: (RelationId, NonZeroU64)) -> Result<(), Error> {
        if (self.table.id, self.table.revision) != expected {
            return Err(Error::Transaction(engine::TransactionError::StaleSchema));
        }
        Ok(())
    }

    pub fn replace_tablets(&mut self, tablets: &[TabletId]) -> Result<(), Error> {
        let [base, indexes @ ..] = tablets else {
            return Err(Error::InvalidCatalog);
        };
        if indexes.len() != self.table.indexes.len() {
            return Err(Error::InvalidCatalog);
        }
        self.table.revision = self.table.next_revision()?;
        self.table.tablet = *base;
        for (index, &tablet) in self.table.indexes.iter_mut().zip(indexes) {
            index.tablet = tablet;
        }
        Ok(())
    }

    pub fn set_declaration(&mut self, definition: &[u8], original: &[u8]) -> Result<(), Error> {
        let relation = self.table.relation.as_mut().ok_or(Error::InvalidCatalog)?;
        relation.definition = definition.to_vec();
        relation.postgres_definition = Some(original.to_vec());
        Ok(())
    }

    pub fn revise(
        &mut self,
        columns: &VersionedColumns,
        dropped_column: Option<u64>,
    ) -> Result<Vec<TabletId>, Error> {
        let definition = columns.encode().map_err(|_| Error::InvalidCatalog)?;
        self.table.revision = self.table.next_revision()?;
        if let Some(relation) = &mut self.table.relation {
            relation.schema.clone_from(&definition);
            relation.revision = self.table.revision;
            relation.indexes.retain(|i| Some(i.column) != dropped_column);
        }
        self.table.definition = definition;
        Ok(self
            .table
            .indexes
            .extract_if(.., |index| Some(index.column) == dropped_column)
            .map(|index| index.tablet)
            .collect())
    }

    pub fn add_index(&mut self, index: Index) -> Result<(), Error> {
        if index.name.is_empty() || index.name.len() > u32::MAX as usize {
            return Err(Error::InvalidCatalog);
        }
        if self
            .table
            .indexes
            .iter()
            .any(|other| other.name.eq_ignore_ascii_case(&index.name))
        {
            return Err(Error::IndexExists);
        }
        self.table.revision = self.table.next_revision()?;
        self.table.indexes.push(index);
        Ok(())
    }

    pub fn drop_index(&mut self, name: &[u8]) -> Result<TabletId, Error> {
        let position = self
            .table
            .indexes
            .iter()
            .position(|index| index.name.eq_ignore_ascii_case(name))
            .ok_or(Error::IndexNotFound)?;
        self.table.revision = self.table.next_revision()?;
        Ok(self.table.indexes.remove(position).tablet)
    }
}

impl CatalogEdit<'_> {
    pub fn stage_create_database(&self, database: &str) -> Result<(), Error> {
        let key = database_key(database)?;
        if self.catalog.database_exists(self.snapshot, database)? {
            return Err(Error::DatabaseExists);
        }
        self.stage_record(&key, None, Some(DATABASE_MARKER))
    }

    pub fn prepare_drop_database(&self, database: &str) -> Result<DatabaseDrop, Error> {
        let key = database_key(database)?;
        if database == DEFAULT_DATABASE {
            return Err(Error::InvalidCatalog);
        }
        let read = self
            .catalog
            .engine
            .read(TABLET, self.snapshot, None)
            .map_err(Error::Tablet)?;
        if !has_database(&read, database)? {
            return Err(Error::DatabaseNotFound);
        }
        let prefix = table_prefix(database)?;
        let mut upper = prefix.clone();
        *upper.last_mut().unwrap() = 1;
        let rows = read
            .scan(ScanRange {
                lower: Included(&prefix),
                upper: Excluded(&upper),
                reverse: false,
                limit: usize::MAX,
            })
            .map_err(Error::Tablet)?;
        let mut tables = Vec::new();
        let mut tablets = Vec::new();
        for row in rows {
            let (key, row) = row.map_err(Error::Tablet)?;
            if row.value.starts_with(b"SPR1") {
                tablets.extend(crate::relation::Table::decode(&row.value)?.tablets());
            } else if !crate::relation::DefinitionKind::matches(&row.value) {
                tablets.extend(Table::decode(&row.value)?.tablets());
            }
            tables.push((key, row.value));
        }
        Ok(DatabaseDrop {
            key,
            tables,
            tablets,
        })
    }

    pub fn stage_drop_database(&self, drop: DatabaseDrop) -> Result<(), Error> {
        for (key, value) in drop.tables {
            self.stage_record(&key, Some(&value), None)?;
        }
        self.stage_record(&drop.key, Some(DATABASE_MARKER), None)
    }

    pub fn stage_rename_table(&self, from: TableName<'_>, to: TableName<'_>) -> Result<(), Error> {
        if from.database != to.database {
            return Err(Error::InvalidCatalog);
        }
        let to_key = to.key()?;
        let from = self.table(from)?;
        self.require_vacant_table(to)?;
        self.stage_record(&from.key, Some(&from.before), None)?;
        self.stage_record(&to_key, None, Some(&from.before))
    }

    pub fn require_vacant_table(&self, name: TableName<'_>) -> Result<(), Error> {
        if self.catalog.relation_record(self.snapshot, name)?.is_some() {
            return Err(Error::TableExists);
        }
        Ok(())
    }

    pub fn stage_create_table(
        &self,
        name: TableName<'_>,
        columns: &VersionedColumns,
        tablet: TabletId,
    ) -> Result<(), Error> {
        let id = self
            .catalog
            .engine
            .allocate_object_id()
            .map_err(Error::Transaction)?
            .get()
            .checked_add(TABLET.0)
            .ok_or(Error::InvalidCatalog)?;
        let oid = self.stage_relation_oid()?;
        let table = Table {
            id: RelationId(id),
            relation: None,
            oid: Some(oid),
            tablet,
            revision: NonZeroU64::MIN,
            definition: columns.encode().map_err(|_| Error::InvalidCatalog)?,
            indexes: Vec::new(),
        };
        self.stage_record(&name.key()?, None, Some(&table.encode()))
    }

    pub fn table(&self, name: TableName<'_>) -> Result<TableEdit, Error> {
        let key = name.key()?;
        let table = self
            .catalog
            .find_table(self.snapshot, name)?
            .ok_or(Error::TableNotFound)?;
        let before = table.encode();
        Ok(TableEdit { key, before, table })
    }

    pub fn stage_table(&self, edit: TableEdit) -> Result<(), Error> {
        self.stage_record(&edit.key, Some(&edit.before), Some(&edit.table.encode()))
    }

    pub fn stage_drop_table(&self, edit: TableEdit) -> Result<(), Error> {
        self.stage_record(&edit.key, Some(&edit.before), None)
    }

    fn stage_relation_oid(&self) -> Result<NonZeroU32, Error> {
        let read = self
            .catalog
            .engine
            .read(TABLET, self.snapshot, None)
            .map_err(Error::Tablet)?;
        let [row] = read
            .get_many(&[OID_COUNTER])
            .map_err(Error::Tablet)?
            .try_into()
            .map_err(|_| Error::InvalidCatalog)?;
        let before = row.as_ref().map(|row| row.value.as_ref());
        let next = match before {
            None => FIRST_USER_OID,
            Some(value) => decode_oid_counter(value)? + 1,
        };
        if next >= LEGACY_OID_START {
            return Err(Error::InvalidCatalog);
        }
        self.stage_record(OID_COUNTER, before, Some(&next.to_le_bytes()))?;
        NonZeroU32::new(next).ok_or(Error::InvalidCatalog)
    }

    fn stage_record(
        &self,
        key: &[u8],
        before: Option<&[u8]>,
        after: Option<&[u8]>,
    ) -> Result<(), Error> {
        let mutation = match (before, after) {
            (None, Some(value)) => Mutation::insert(key, value),
            (Some(before), Some(value)) => Mutation::update(key, value, before),
            (Some(before), None) => Mutation::delete_row(key, Some(key), before),
            (None, None) => return Err(Error::InvalidCatalog),
        };
        let engine = self.catalog.engine;
        let statement = engine.begin_statement(self.tx).map_err(Error::Transaction)?;
        let write = engine.write_in_statement(self.tx, &statement, TABLET.into(), mutation);
        let end = engine.end_statement(self.tx, &statement, write.is_err());
        // Report the catalog write failure even if statement rollback also failed.
        write.map_err(|error| match error {
            engine::TabletError::Transaction(error) if before.is_some() => Error::Transaction(error),
            error => Error::Tablet(error),
        })?;
        end.map_err(Error::Transaction)
    }
}
