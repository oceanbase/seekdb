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
use std::collections::BTreeMap;

type Settings = BTreeMap<String, String>;

#[derive(Default)]
pub struct LoginDefaults {
    pub global: Settings,
    pub database: Settings,
    pub role: Settings,
    pub database_role: Settings,
}

impl DbRoleSetting {
    pub(crate) fn id(db: Oid, role: Oid) -> i64 {
        (i64::from(db) << 32) | i64::from(role)
    }

    pub(crate) fn settings(&self) -> Result<Settings> {
        if self._key != Self::id(self.setdatabase, self.setrole) {
            return Err(Error::InvalidCatalog);
        }
        let mut result = Settings::new();
        for pair in
            sql_types::postgres::decode_text_array(&self.setconfig).ok_or(Error::InvalidCatalog)?
        {
            let (name, value) = pair.split_once('=').ok_or(Error::InvalidCatalog)?;
            if name.is_empty() || result.insert(name.to_owned(), value.to_owned()).is_some() {
                return Err(Error::InvalidCatalog);
            }
        }
        Ok(result)
    }
}

impl Reader<'_> {
    pub(crate) fn role_id(self, name: &str) -> Result<Oid> {
        self.lookup::<Role>(Oid(2676), name.as_bytes())?
            .map(|role| role.oid)
            .ok_or_else(|| Error::MissingMember("role", name.into()))
    }
}

impl DatabaseCatalog<'_> {
    // Database removal must not miss settings published for the old OID.
    // Ordinary setting writes can proceed concurrently on different keys.
    pub fn lock_settings(&self, tx: &dyn catalog_storage::Edit, mode: catalog_storage::ObjectLockMode) -> Result<()> {
        self.lock_relation(tx, DbRoleSetting::DEF.oid, mode, false)
    }

    // Database and default ACLs have no individual object lock. Only
    // their writers need serialization, scoped to the relevant catalog.
    pub fn lock_database_acls(&self, tx: &dyn catalog_storage::Edit) -> Result<()> {
        self.lock_relation(tx, Database::DEF.oid, catalog_storage::ObjectLockMode::ShareRowExclusive, false)
    }

    pub fn lock_default_acls(&self, tx: &dyn catalog_storage::Edit) -> Result<()> {
        self.lock_relation(tx, DefaultAcl::DEF.oid, catalog_storage::ObjectLockMode::ShareRowExclusive, false)
    }

    pub fn login_defaults(&self, snapshot: &dyn catalog_storage::View, user: &str) -> Result<LoginDefaults> {
        let read = self.local(snapshot);
        let db = Oid(self.db.0);
        let role = read.role_id(user)?;
        let get = |db, role| -> Result<Settings> {
            Ok(read
                .get::<DbRoleSetting>(DbRoleSetting::id(db, role))?
                .map(|row| row.settings())
                .transpose()?
                .unwrap_or_default())
        };
        Ok(LoginDefaults {
            global: get(Oid::INVALID, Oid::INVALID)?,
            database: get(db, Oid::INVALID)?,
            role: get(Oid::INVALID, role)?,
            database_role: get(db, role)?,
        })
    }
}
