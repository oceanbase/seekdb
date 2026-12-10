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

use std::ops::Bound::{Excluded, Included};

use tablet_storage::TabletRead;
use transaction::{Isolation, ScanRange, Snapshot};

use super::{
    check_name, decode_bytes, encode_bytes, has_database, table_prefix, TableName, TABLET,
};
use crate::{Error, Instance};

pub(super) const KEY_TAG: u8 = 3;
const FORMAT: &[u8; 4] = b"SVW1";

pub struct View {
    source_database: String,
    source_table: String,
    pub columns: Vec<Vec<u8>>,
}

impl View {
    pub fn source(&self) -> TableName<'_> {
        TableName {
            database: &self.source_database,
            table: &self.source_table,
        }
    }

    fn encode(source: TableName<'_>, columns: &[Vec<u8>]) -> Result<Vec<u8>, Error> {
        if columns.is_empty() {
            return Err(Error::InvalidCatalog);
        }
        let mut value = FORMAT.to_vec();
        encode_bytes(&mut value, source.database.as_bytes());
        encode_bytes(&mut value, source.table.as_bytes());
        for column in columns {
            name(column)?;
            encode_bytes(&mut value, column);
        }
        Ok(value)
    }

    pub(super) fn decode(value: &[u8]) -> Result<Self, Error> {
        let value = value.strip_prefix(FORMAT).ok_or(Error::InvalidCatalog)?;
        let (database, rest) = decode_bytes(value)?;
        let (table, mut rest) = decode_bytes(rest)?;
        let source_database = name(database)?.to_owned();
        let source_table = name(table)?.to_owned();
        let mut columns = Vec::new();
        while !rest.is_empty() {
            let (column, tail) = decode_bytes(rest)?;
            name(column)?;
            columns.push(column.to_vec());
            rest = tail;
        }
        if columns.is_empty() {
            return Err(Error::InvalidCatalog);
        }
        Ok(Self {
            source_database,
            source_table,
            columns,
        })
    }
}

fn name(bytes: &[u8]) -> Result<&str, Error> {
    let name = std::str::from_utf8(bytes).map_err(|_| Error::InvalidCatalog)?;
    check_name(name)?;
    Ok(name)
}

fn view_key(view: TableName<'_>) -> Result<Vec<u8>, Error> {
    let mut key = view.key()?;
    key[0] = KEY_TAG;
    Ok(key)
}

pub(super) fn records(
    catalog: &TabletRead,
    database: &str,
) -> Result<Vec<(Vec<u8>, std::sync::Arc<[u8]>)>, Error> {
    let mut prefix = table_prefix(database)?;
    prefix[0] = KEY_TAG;
    let mut upper = prefix.clone();
    *upper.last_mut().unwrap() = 1;
    catalog
        .scan(ScanRange {
            lower: Included(&prefix),
            upper: Excluded(&upper),
            reverse: false,
            limit: usize::MAX,
        })
        .map_err(Error::Tablet)?
        .map(|row| {
            let (key, row) = row.map_err(Error::Tablet)?;
            Ok((key.to_vec(), row.value))
        })
        .collect()
}

impl Instance {
    fn view_record(
        &self,
        snapshot: &Snapshot,
        view: TableName<'_>,
    ) -> Result<Option<std::sync::Arc<[u8]>>, Error> {
        let catalog = self
            .tablets
            .pin_read(TABLET, snapshot)
            .map_err(Error::Tablet)?;
        if !has_database(&catalog, view.database)? {
            return Err(Error::DatabaseNotFound);
        }
        Ok(catalog
            .get_many(&[&view_key(view)?])
            .map_err(Error::Tablet)?
            .pop()
            .flatten()
            .map(|row| row.value))
    }

    pub fn find_view(
        &self,
        snapshot: &Snapshot,
        view: TableName<'_>,
    ) -> Result<Option<View>, Error> {
        self.view_record(snapshot, view)?
            .as_deref()
            .map(View::decode)
            .transpose()
    }

    pub fn create_updatable_view(
        &self,
        view: TableName<'_>,
        source: TableName<'_>,
        expected: &super::Table,
        columns: &[Vec<u8>],
        replace: bool,
    ) -> Result<(), Error> {
        let key = view_key(view)?;
        let _guard = self.ddl.lock().map_err(|_| Error::InvalidCatalog)?;
        let snapshot = self.engine.snapshot(None).map_err(Error::Transaction)?;
        if self.find_table(&snapshot, view)?.is_some() {
            return Err(Error::TableExists);
        }
        let table = self
            .find_table(&snapshot, source)?
            .ok_or(Error::TableNotFound)?;
        if table.tablet != expected.tablet || table.revision != expected.revision {
            return Err(Error::Transaction(transaction::Error::StaleSchema));
        }
        let before = self.view_record(&snapshot, view)?;
        if before.is_some() && !replace {
            return Err(Error::TableExists);
        }
        let bytes = View::encode(source, columns)?;
        let tx = self
            .engine
            .begin(Isolation::ReadCommitted, false)
            .map_err(Error::Transaction)?;
        self.finish_catalog(
            &tx,
            self.change_catalog_record(&tx, &key, before.as_deref(), Some(&bytes)),
        )
    }

    pub fn drop_views(&self, names: &[TableName<'_>], if_exists: bool) -> Result<(), Error> {
        let _guard = self.ddl.lock().map_err(|_| Error::InvalidCatalog)?;
        let snapshot = self.engine.snapshot(None).map_err(Error::Transaction)?;
        let mut records = std::collections::BTreeMap::new();
        for &view in names {
            match self.view_record(&snapshot, view) {
                Ok(Some(row)) => {
                    records.insert(view_key(view)?, row);
                }
                Ok(None) | Err(Error::DatabaseNotFound) if if_exists => (),
                Ok(None) => return Err(Error::TableNotFound),
                Err(error) => return Err(error),
            }
        }
        if records.is_empty() {
            return Ok(());
        }
        let tx = self
            .engine
            .begin(Isolation::ReadCommitted, false)
            .map_err(Error::Transaction)?;
        let staged = records
            .into_iter()
            .try_for_each(|(key, row)| self.change_catalog_record(&tx, &key, Some(&row), None));
        self.finish_catalog(&tx, staged)
    }
}
