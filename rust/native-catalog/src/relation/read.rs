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

use super::{CatalogTable, DefinitionKind, Table, role_key};
use crate::{
    Catalog, DATABASE_MARKER, DEFAULT_DATABASE, Error, TABLET, TableName, has_database,
    table_prefix,
};
use engine::{ScanRange, Snapshot};
use std::ops::Bound::{Excluded, Included};

impl Catalog<'_> {
    pub fn list_databases(&self, snapshot: &Snapshot) -> Result<Vec<String>, Error> {
        let read = self
            .engine
            .read(TABLET, snapshot, None)
            .map_err(Error::Tablet)?;
        let rows = read
            .scan(ScanRange {
                lower: Included(&[0]),
                upper: Excluded(&[1]),
                reverse: false,
                limit: usize::MAX,
            })
            .map_err(Error::Tablet)?;
        let mut names = vec![DEFAULT_DATABASE.to_owned()];
        for row in rows {
            let (key, row) = row.map_err(Error::Tablet)?;
            if row.value.as_ref() != DATABASE_MARKER {
                return Err(Error::InvalidCatalog);
            }
            let name = std::str::from_utf8(&key[1..]).map_err(|_| Error::InvalidCatalog)?;
            if name != DEFAULT_DATABASE {
                names.push(name.to_owned());
            }
        }
        Ok(names)
    }

    pub fn list_relations(
        &self,
        snapshot: &Snapshot,
        database: &str,
    ) -> Result<Vec<CatalogTable>, Error> {
        let read = self
            .engine
            .read(TABLET, snapshot, None)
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
        for row in rows {
            let (key, row) = row.map_err(Error::Tablet)?;
            let name = key
                .strip_prefix(prefix.as_slice())
                .ok_or(Error::InvalidCatalog)?;
            let name = std::str::from_utf8(name)
                .map_err(|_| Error::InvalidCatalog)?
                .to_owned();
            if !DefinitionKind::matches(&row.value) {
                tables.push(CatalogTable {
                    name,
                    table: Table::decode(&row.value)?,
                });
            }
        }
        Ok(tables)
    }

    pub fn role_login(&self, snapshot: &Snapshot, name: &str) -> Result<Option<bool>, Error> {
        let key = role_key(name)?;
        let read = self
            .engine
            .read(TABLET, snapshot, None)
            .map_err(Error::Tablet)?;
        let row = read
            .get_many(&[&key])
            .map_err(Error::Tablet)?
            .pop()
            .flatten();
        match row.as_ref().map(|row| row.value.as_ref()) {
            None => Ok(None),
            Some([0]) => Ok(Some(false)),
            Some([1]) => Ok(Some(true)),
            _ => Err(Error::InvalidCatalog),
        }
    }

    pub fn find_definition(
        &self,
        kind: DefinitionKind,
        snapshot: &Snapshot,
        name: TableName<'_>,
    ) -> Result<Option<Vec<u8>>, Error> {
        let catalog = self
            .engine
            .read(TABLET, snapshot, None)
            .map_err(Error::Tablet)?;
        let row = catalog
            .get_many(&[&kind.key(name)?])
            .map_err(Error::Tablet)?
            .pop()
            .flatten();
        Ok(row.and_then(|row| row.value.strip_prefix(kind.prefix()).map(<[u8]>::to_vec)))
    }

    pub fn list_definitions(
        &self,
        kind: DefinitionKind,
        snapshot: &Snapshot,
        database: &str,
    ) -> Result<Vec<(String, Vec<u8>)>, Error> {
        let catalog = self
            .engine
            .read(TABLET, snapshot, None)
            .map_err(Error::Tablet)?;
        let prefix = table_prefix(database)?;
        let mut upper = prefix.clone();
        *upper.last_mut().unwrap() = 1;
        let rows = catalog
            .scan(ScanRange {
                lower: Included(&prefix),
                upper: Excluded(&upper),
                reverse: false,
                limit: usize::MAX,
            })
            .map_err(Error::Tablet)?;
        let mut views = Vec::new();
        for row in rows {
            let (key, row) = row.map_err(Error::Tablet)?;
            if let Some(source) = row.value.strip_prefix(kind.prefix()) {
                let name =
                    std::str::from_utf8(&key[prefix.len()..]).map_err(|_| Error::InvalidCatalog)?;
                let name = if kind == DefinitionKind::Function {
                    name.strip_suffix(DefinitionKind::FUNCTION_SUFFIX)
                        .ok_or(Error::InvalidCatalog)?
                } else {
                    name
                };
                views.push((name.to_owned(), source.to_vec()));
            }
        }
        Ok(views)
    }

    pub fn find_relation<'a>(
        &self,
        snapshot: &Snapshot,
        name: impl Into<TableName<'a>>,
    ) -> Result<Option<Table>, Error> {
        self.relation_record(snapshot, name.into())?
            .filter(|value| !DefinitionKind::matches(value))
            .map(|value| Table::decode(&value))
            .transpose()
    }

    pub(crate) fn relation_record(
        &self,
        snapshot: &Snapshot,
        name: TableName<'_>,
    ) -> Result<Option<std::sync::Arc<[u8]>>, Error> {
        let read = self
            .engine
            .read(TABLET, snapshot, None)
            .map_err(Error::Tablet)?;
        if !has_database(&read, name.database)? {
            return Err(Error::DatabaseNotFound);
        }
        Ok(read
            .get_many(&[&name.key()?])
            .map_err(Error::Tablet)?
            .pop()
            .flatten()
            .map(|row| row.value))
    }
}
