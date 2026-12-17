// Copyright (c) 2025 OceanBase.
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

use crate::{select::ReadSource, RowStore};
use crate::{ColumnDefault, ReadCatalog, ReadTable, TableReference, WriteColumn, WriteTable};
use catalog::{Oid, Relation};
use catalog_types::FulltextIndex;
use engine::{Snapshot, Transaction};
use std::cell::RefCell;

mod scan;
mod write;
pub(crate) use scan::NoIndex;
pub(crate) use write::Writer;

pub(crate) use catalog::RelationVersion;

pub(crate) struct Access<'a> {
    pub bindings: RefCell<Vec<Relation>>,
    pub owner: Option<&'a Transaction>,
    pub reads: Option<&'a RefCell<catalog::StatementReads>>,
    pub instance: &'a RowStore,
    pub state: &'a sql_session::SessionState,
    pub snapshot: Snapshot,
}

pub(crate) fn table_name<'a>(
    source: TableReference<'a>,
) -> error::Result<catalog::TableName<'a>> {
    let table = std::str::from_utf8(source.name).map_err(|_| sql_error::syntax())?;
    let schema = match source.schema {
        Some(name) => std::str::from_utf8(name).map_err(|_| sql_error::syntax())?,
        None => "",
    };
    Ok(catalog::TableName {
        schema,
        table,
    })
}

impl Access<'_> {
    /// Resolving a relation may wait on a DDL lock. An invalidation during
    /// that wait can also invalidate a negative routine lookup.
    pub(crate) fn needs_rebind<T>(&self, binding: &error::Result<T>) -> error::Result<bool> {
        if binding.as_ref().is_err_and(|error| !error.is::<sql_error::Diagnostic>())
            || self.snapshot.catalog_generation().is_some()
        {
            return Ok(false);
        }
        // Private writes disable cache use even if there was no concurrent
        // DDL. Check the committed generation to avoid retrying on data writes.
        let latest = self.instance.engine().snapshot(None)?;
        Ok(latest.catalog_generation().is_none_or(|version| version > self.snapshot.version()))
    }

    pub fn resolver(&self) -> error::Result<catalog::Resolver<'_, '_>> {
        Ok(self.instance.catalog()?.resolver(&self.snapshot).with_search_path(crate::session::environment::search_path(self.state)))
    }

    pub fn bind(&self, table: Relation) -> RelationVersion {
        let version = table.version();
        self.bindings.borrow_mut().push(table);
        version
    }

    pub fn resolve(&self, version: &RelationVersion) -> error::Result<Relation> {
        self.bindings
            .borrow()
            .iter()
            .find(|table| table.version() == *version)
            .cloned()
            .ok_or_else(sql_error::invalid_row)
    }

    pub(crate) fn lookup(
        &self,
        name: catalog::TableName<'_>,
        mode: engine::ObjectLockMode,
    ) -> error::Result<Option<Relation>> {
        self.lookup_with_wait(name, mode, false)
    }

    pub(crate) fn lookup_with_wait(
        &self,
        name: catalog::TableName<'_>,
        mode: engine::ObjectLockMode,
        nowait: bool,
    ) -> error::Result<Option<Relation>> {
        self.lookup_locked(name, mode, nowait, |relation| Ok(relation.open()?))
    }

    /// Recheck the identity after a lock wait for both tables and stored views.
    fn lookup_locked<T>(
        &self,
        name: catalog::TableName<'_>,
        mode: engine::ObjectLockMode,
        nowait: bool,
        open: impl Fn(&catalog::ResolvedRelation<'_, '_>) -> error::Result<T>,
    ) -> error::Result<Option<T>> {
        let engine = self.instance.engine();
        let catalog = self.instance.catalog()?;
        let path = crate::session::environment::search_path(self.state);
        let find = |view: &Snapshot| -> error::Result<Option<(Oid, T)>> {
            catalog.resolver(view).with_search_path(path).relation(name)?
                .map(|relation| Ok((relation.oid(), open(&relation)?))).transpose()
        };
        let Some(tx) = self.owner else {
            let table = find(&self.snapshot)?;
            if let (Some(reads), Some((oid, _))) = (self.reads, &table) {
                reads.borrow_mut().record(catalog, *oid)?;
            }
            return Ok(table.map(|(_, source)| source));
        };
        let mut snapshot = engine.catalog_snapshot(tx)?;
        loop {
            let Some((oid, source)) = find(&snapshot)? else {
                return Ok(None);
            };
            catalog.lock_relation(&engine.catalog_transaction(tx), oid, mode, nowait)?;
            let current = engine.catalog_snapshot(tx)?;
            if current.version() == snapshot.version() {
                return Ok(Some(source));
            }
            let latest = find(&current)?;
            if latest
                .as_ref()
                .is_none_or(|(current_oid, _)| *current_oid == oid)
            {
                return Ok(latest.map(|(_, source)| source));
            }
            snapshot = current;
        }
    }

    pub(crate) fn table(&self, source: TableReference<'_>) -> error::Result<Relation> {
        self.open(source, engine::ObjectLockMode::AccessShare)
    }

    fn open(
        &self,
        source: TableReference<'_>,
        mode: engine::ObjectLockMode,
    ) -> error::Result<Relation> {
        let name = table_name(source)?;
        self.lookup(name, mode)?
            .ok_or_else(|| crate::diagnostic::missing_relation(name.table))
    }

    pub(crate) fn write_table(
        &self,
        source: TableReference<'_>,
    ) -> error::Result<WriteTable<RelationVersion>> {
        let table = self.open(source, engine::ObjectLockMode::RowExclusive)?;
        if table.is_system() {
            return Err(sql_error::unsupported());
        }
        let columns = table
            .codec()
            .columns()
            .iter()
            .enumerate()
            .map(|(slot, column)| WriteColumn {
                primary: slot == table.codec().primary_slot(),
                id: column.id,
                sql_type: column.column_type.sql_type.clone(),
                default: table
                    .codec()
                    .default_value(slot)
                    .cloned()
                    .map_or(ColumnDefault::Absent, ColumnDefault::Constant),
            })
            .collect();
        Ok(WriteTable {
            catalog: table.metadata(),
            handle: self.bind(table),
            name: source.name.to_vec(),
            columns,
        })
    }
}

impl ReadCatalog for &Access<'_> {
    type Metadata = Relation;
    type Table = RelationVersion;
    type Index = Oid;

    fn lookup_source(&mut self, source: TableReference<'_>) -> error::Result<ReadSource<Relation>> {
        let name = table_name(source)?;
        self.lookup_locked(name, engine::ObjectLockMode::AccessShare, false, |relation| {
            if relation.is_view() {
                return Ok(ReadSource::View(Box::new(relation.view_query()?)));
            }
            let table = relation.open()?;
            Ok(ReadSource::Table(ReadTable {
                name: source.name.to_vec(),
                columns: table.metadata(),
                slots: table.codec().columns().iter().map(|column| column.id).collect(),
                primary_key: Some(table.codec().columns()[table.codec().primary_slot()].id),
                ordinary_columns: true,
                fulltext_columns: false,
                handle: table,
            }))
        })?.ok_or_else(|| crate::diagnostic::missing_relation(name.table))
    }

    fn authorize_select(&mut self, table: Relation) -> error::Result<RelationVersion> {
        Ok(self.bind(table))
    }

    fn require_base_storage(&mut self, _: &RelationVersion) -> error::Result<()> {
        Ok(())
    }
    fn fulltext_indexes(&mut self, _: &RelationVersion) -> error::Result<Vec<FulltextIndex>> {
        Ok(Vec::new())
    }
    fn find_index<V>(
        &mut self,
        table: &RelationVersion,
        _: u64,
        allowed: impl Fn(&[u8]) -> bool,
        mut match_column: impl FnMut(u64) -> Option<V>,
    ) -> error::Result<Option<(Oid, V)>> {
        Ok(self
            .resolve(table)?
            .indexes()
            .iter()
            .filter(|index| allowed(&index.name))
            .find_map(|index| match_column(index.column).map(|value| (index.oid, value))))
    }
}
