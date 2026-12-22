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
    // Serialize edits before reading the settings to be changed or removed.
    pub fn lock_settings(&self, tx: &dyn catalog_storage::Edit) -> Result<()> {
        self.lock_relation(
            tx,
            DbRoleSetting::DEF.oid,
            catalog_storage::ObjectLockMode::ShareRowExclusive,
            false,
        )
    }

    // PG uses compatible catalog locks. Our settings and membership cleanup
    // still needs an exclusive writer, so never wait for it while holding a
    // new role OID or database row, or wait for those targets under it.
    pub fn lock_drop_targets<T>(
        &self, tx: &impl catalog_storage::SchemaChange, acquire: impl Fn() -> Result<T>,
    ) -> error::Result<T> {
        #[derive(Debug, thiserror::Error)]
        #[error("retry catalog cleanup")]
        struct Retry;

        loop {
            let attempt = tx.with_savepoint(|| {
                let target = acquire()?;
                if let Err(err) = self.lock_relation(
                    tx, DbRoleSetting::DEF.oid, catalog_storage::ObjectLockMode::ShareRowExclusive, true,
                ) {
                    let err = error::Error::from(err);
                    if matches!(err.find::<error::transaction::Failure>(), Some(error::transaction::Failure::Conflict)) {
                        return Err(Retry.into());
                    }
                    return Err(err);
                }
                Ok(target)
            });
            match attempt {
                Err(e) if e.downcast_ref::<Retry>().is_some() => {}
                other => return other,
            }
            // Roll back just the wait so the next attempt starts without the
            // barrier. Lock timeouts, cancellation and rollback errors escape.
            let wait = tx.with_savepoint::<()>(|| {
                self.lock_settings(tx)?;
                Err(Retry.into())
            });
            if let Err(e) = wait {
                if e.downcast_ref::<Retry>().is_none() {
                    return Err(e);
                }
            }
        }
    }

    /// Stabilize role membership before acquiring the snapshot used for
    /// DDL. Role removal takes the conflicting shared-catalog writer lock.
    pub fn pin_roles(&self, tx: &dyn catalog_storage::Edit) -> Result<()> {
        self.lock_relation(tx, DbRoleSetting::DEF.oid, catalog_storage::ObjectLockMode::Share, false)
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
