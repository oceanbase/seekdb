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

/// Identity and verifier from one committed catalog snapshot. Never log key material.
pub struct LoginRole {
    pub id: u32,
    pub name: String,
    pub superuser: bool,
    pub connection_limit: i64,
    pub verifier: Option<String>,
}

impl LoginRole {
    /// Only a change to the authenticated identity invalidates a SCRAM proof.
    pub fn same_identity(&self, other: &Self) -> bool {
        self.id == other.id && self.name == other.name && self.verifier == other.verifier
    }

    /// Every edit to pg_authid invalidates the row's primary-key slot at commit.
    /// This checks the in-memory generation without fetching the row again.
    pub fn is_current(&self, snapshot: &dyn catalog_storage::View) -> bool {
        let slot = crate::cache::slot(Role::DEF.tablet(GLOBAL), &row_store::key(self.id.into()));
        snapshot.cache_generation(slot).is_some()
    }
}

impl ClusterCatalog {
    pub fn login_role(&self, snapshot: &dyn catalog_storage::View, name: &str) -> Result<Option<LoginRole>> {
        Ok(self.shared(snapshot).lookup::<Role>(Oid(2676), name.as_bytes())?
            .filter(|r| r.rolcanlogin != 0)
            .map(|r| LoginRole {
                id: r.oid.0,
                name: r.rolname,
                superuser: r.rolsuper != 0,
                connection_limit: r.rolconnlimit,
                verifier: r.rolpassword,
            }))
    }
}

impl DatabaseCatalog<'_> {
    // Serialize edits before reading the settings to be changed or removed.
    pub fn lock_settings(&self, tx: &dyn catalog_storage::Edit) -> Result<()> {
        self.lock_relation(
            tx,
            DbRoleSetting::DEF.oid,
            catalog_storage::ObjectLockMode::ShareRowExclusive,
            false,
        )
    }

    // Role and database cleanup also remove settings. Take the settings
    // writer only after locking their targets, without waiting under them.
    pub fn lock_drop_targets<T>(
        &self, tx: &impl catalog_storage::SchemaChange, acquire: impl Fn() -> Result<T>,
    ) -> error::Result<T> {
        with_lock_retry(tx, || {
            let target = acquire()?;
            let settings = catalog_storage::LockObject {
                kind: catalog_storage::ObjectLockKind::Table,
                id: self.db.relation_lock(DbRoleSetting::DEF.oid)?,
            };
            lock_or_retry(tx, settings, catalog_storage::ObjectLockMode::ShareRowExclusive)?;
            Ok(target)
        })
    }

    /// Pin roles referenced by DDL against concurrent removal.
    pub fn pin_roles(&self, tx: &dyn catalog_storage::Edit) -> Result<()> {
        self.lock_relation(tx, DbRoleSetting::DEF.oid, catalog_storage::ObjectLockMode::Share, false)
    }

    pub fn login_defaults(&self, snapshot: &dyn catalog_storage::View, user: &str) -> Result<LoginDefaults> {
        let read = self.local(snapshot);
        let db = Oid(self.db.0);
        let role = read.role_id(user)?;
        read.require_database(role, sql_types::postgres::acl::Privileges::CONNECT)?;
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
