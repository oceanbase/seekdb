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

//! Session identity and the catalog used by native SQL execution.

use cxx::UniquePtr;

use crate::bridge::ffi::{NativeCatalog, NativeCatalogAccess, open_native_catalog};

/// Identity supplied by the trusted server authentication boundary.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SessionIdentity {
    connection_id: u32,
    user_id: u64,
}

impl SessionIdentity {
    pub fn from_authenticated_user(connection_id: u32, user_id: u64) -> Self {
        Self { connection_id, user_id }
    }
}

pub struct Session {
    identity: SessionIdentity,
    database: Option<Vec<u8>>,
}

impl Session {
    pub fn new(identity: SessionIdentity, database: Option<Vec<u8>>) -> Self {
        Self { identity, database }
    }

    pub(crate) fn connection_id(&self) -> u32 {
        self.identity.connection_id
    }

    pub fn catalog(&self) -> Result<Catalog<'_>, CatalogError> {
        let (guard, version) = current_catalog()?;
        Ok(Catalog { session: self, guard, version })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Access {
    Select,
    Insert,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CatalogError {
    NoDatabase,
    InvalidIdentifier,
    StaleCatalog,
    WrongSession,
    WrongAccess,
    Engine(i32),
    InvalidHandle,
}

pub struct Catalog<'session> {
    session: &'session Session,
    guard: UniquePtr<NativeCatalog>,
    version: i64,
}

pub struct Table {
    database_id: u64,
    table_id: u64,
    table_version: i64,
    catalog_version: i64,
    identity: SessionIdentity,
    access: Access,
}

impl Table {
    pub(crate) fn catalog_version(&self) -> i64 {
        self.catalog_version
    }

    pub fn database_id(&self) -> u64 {
        self.database_id
    }

    pub fn id(&self) -> u64 {
        self.table_id
    }

    pub fn version(&self) -> i64 {
        self.table_version
    }
}

impl Catalog<'_> {
    pub fn version(&self) -> i64 {
        self.version
    }

    pub fn validate(&self, table: &Table, access: Access) -> Result<(), CatalogError> {
        if table.identity != self.session.identity {
            return Err(CatalogError::WrongSession);
        }
        if table.access != access {
            return Err(CatalogError::WrongAccess);
        }
        if table.catalog_version != self.version {
            return Err(CatalogError::StaleCatalog);
        }
        self.ensure_current()
    }

    pub fn resolve(
        &mut self,
        database: Option<&[u8]>,
        table: &[u8],
        access: Access,
    ) -> Result<Table, CatalogError> {
        let database = database.or(self.session.database.as_deref()).ok_or(CatalogError::NoDatabase)?;
        if !valid_identifier(database) || !valid_identifier(table) {
            return Err(CatalogError::InvalidIdentifier);
        }
        self.ensure_current()?;
        let operation = match access {
            Access::Select => NativeCatalogAccess::Select,
            Access::Insert => NativeCatalogAccess::Insert,
        };
        let facts = self.guard.pin_mut().resolve(self.session.identity.user_id, database, table, operation);
        if facts.code != 0 {
            return Err(CatalogError::Engine(facts.code));
        }
        Ok(Table {
            database_id: facts.database_id,
            table_id: facts.table_id,
            table_version: facts.table_version,
            catalog_version: self.version,
            identity: self.session.identity,
            access,
        })
    }

    fn ensure_current(&self) -> Result<(), CatalogError> {
        let (_, current) = current_catalog()?;
        if current != self.version {
            return Err(CatalogError::StaleCatalog);
        }
        Ok(())
    }
}

fn current_catalog() -> Result<(UniquePtr<NativeCatalog>, i64), CatalogError> {
    let mut version = 0;
    let mut code = 0;
    let guard = open_native_catalog(&mut version, &mut code);
    if code != 0 {
        return Err(CatalogError::Engine(code));
    }
    if guard.is_null() {
        return Err(CatalogError::InvalidHandle);
    }
    Ok((guard, version))
}

fn valid_identifier(name: &[u8]) -> bool {
    !name.is_empty() && name.len() <= i32::MAX as usize && !name.contains(&0)
}
