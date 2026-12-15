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

pub struct TableEdit {
    pub(super) before: Class,
    pub(super) table: Table,
}

impl TableEdit {
    pub fn table(&self) -> &Table {
        &self.table
    }

    pub fn require_identity(&self, expected: RelationVersion) -> Result<(), Error> {
        if self.table.version() != expected {
            return Err(Error::Transaction(engine::TransactionError::Outcome(
                error::transaction::Failure::StaleSchema,
            )));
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
        self.advance_revision()?;
        self.table.tablet = *base;
        for (index, &tablet) in self.table.indexes.iter_mut().zip(indexes) {
            index.tablet = tablet;
        }
        Ok(())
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
        self.advance_revision()?;
        self.table.indexes.push(index);
        Ok(())
    }

    pub fn advance_revision(&mut self) -> Result<(), Error> {
        self.table.revision = self.table.next_revision()?;
        Ok(())
    }
}

impl CatalogEdit<'_> {
    pub fn table(&self, name: TableName<'_>) -> Result<TableEdit, Error> {
        self.lock_table(name, engine::ObjectLockMode::AccessExclusive)
    }

    pub fn lock_table(
        &self,
        name: TableName<'_>,
        mode: engine::ObjectLockMode,
    ) -> Result<TableEdit, Error> {
        let before = self.lock_class(name, "r", mode)?;
        let table = self.writer().read.open(&before)?;
        Ok(TableEdit { before, table })
    }

    pub(super) fn lock_class(
        &self,
        name: TableName<'_>,
        expected: &str,
        mode: engine::ObjectLockMode,
    ) -> Result<Class, Error> {
        let r = self.writer().read;
        let ns = self.lock_namespace(r, name.schema, false)?;
        let before = r.class(name.table, ns.oid)?.ok_or(Error::TableNotFound)?;
        if before.relkind != expected {
            return Err(Error::WrongObjectType);
        }
        self.catalog
            .lock_relation(self.tx, before.oid, mode, false)?;
        let latest = self.catalog.engine.catalog_snapshot(self.tx)?;
        if latest.version() != self.snapshot.version() {
            let current = self.catalog.local(&latest);
            // Creating a view adds incoming edges without revising pg_class.
            // Rebind after a lock wait if the deletion closure could change.
            let object = ObjectAddress::relation(before.oid);
            if current.class(name.table, ns.oid)?.as_ref() != Some(&before)
                || (mode == engine::ObjectLockMode::AccessExclusive
                    && r.incoming(object)? != current.incoming(object)?)
            {
                return Err(Error::Transaction(engine::TransactionError::Outcome(
                    error::transaction::Failure::StaleSchema,
                )));
            }
        }
        Ok(before)
    }

    pub fn stage_rename_table(&self, from: TableName<'_>, to: TableName<'_>) -> Result<(), Error> {
        if from.schema != to.schema {
            return Err(Error::InvalidCatalog);
        }
        let edit = self.table(from)?;
        self.require_vacant_table(to)?;
        let w = self.writer();
        let mut new = edit.before.clone();
        new.relname = to.table.into();
        w.change(Some(&edit.before.row_type()), Some(&new.row_type()))?;
        w.change(Some(&edit.before), Some(&new))
    }
}
