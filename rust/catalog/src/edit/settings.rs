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

impl ClusterEdit<'_> {
    pub fn alter_defaults(
        &self,
        database: Option<&str>,
        role: Option<&str>,
        key: Option<&str>,
        value: Option<&str>,
    ) -> Result<(), Error> {
        let w = self.shared();
        let db = match database {
            Some(name) => Oid(w.read.database(name)?.db.0),
            None => Oid::INVALID,
        };
        let role = role
            .map(|name| w.read.role_id(name))
            .transpose()?
            .unwrap_or(Oid::INVALID);
        w.pin_role(role)?;
        let id = DbRoleSetting::id(db, role);
        let old = w.read.get::<DbRoleSetting>(id)?;
        let mut entries = old
            .as_ref()
            .map(DbRoleSetting::settings)
            .transpose()?
            .unwrap_or_default();
        match (key, value) {
            (Some(key), Some(value)) => {
                entries.insert(key.to_owned(), value.to_owned());
            }
            (Some(key), None) => {
                entries.remove(key);
            }
            (None, None) => entries.clear(),
            (None, Some(_)) => return Err(Error::InvalidCatalog),
        }
        // As in AlterSetting, update/delete the tuple selected by this
        // command. For an absent tuple let the unique index arbitrate inserts.
        if old.is_some() {
            use catalog_storage::RowLockResult;
            let row_key = row_store::key(id);
            match self.tx.lock_row(DbRoleSetting::DEF.tablet(GLOBAL), &row_key, self.snapshot.version())? {
                RowLockResult::Locked => {}
                RowLockResult::Updated => return Err(Error::TupleUpdated),
                RowLockResult::Deleted => return Err(Error::TupleDeleted),
            }
        }
        if entries.is_empty() {
            if let Some(old) = old {
                w.remove(&old)?;
            }
            return Ok(());
        }
        let setconfig = sql_types::postgres::encode_text_array(
            entries
                .into_iter()
                .map(|(name, value)| format!("{name}={value}")),
        );
        let new = DbRoleSetting {
            _key: id,
            setdatabase: db,
            setrole: role,
            setconfig,
        };
        w.change(old.as_ref(), Some(&new))
    }
}
