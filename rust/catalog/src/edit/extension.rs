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
use catalog_storage::{LockObject, ObjectLockKind, ObjectLockMode};
use sql_types::postgres::acl::Privileges;

pub enum ExtensionDeclaration {
    Declared,
    Existing,
    Unavailable,
}

impl Extension {
    pub(crate) fn plpgsql() -> Self {
        Self {
            oid: Oid(13807),
            extname: "plpgsql".into(),
            extowner: role::SUPERUSER,
            extnamespace: crate::PG_CATALOG,
            extrelocatable: 0,
            extversion: "1.0".into(),
        }
    }
}

impl CatalogEdit<'_> {
    /// Optional packages are database-wide declarations. They have no member
    /// objects or target schema, so keep the marker in the system namespace
    /// and never advertise an upstream package version.
    pub fn declare_extension(&self, name: &str) -> Result<ExtensionDeclaration, Error> {
        // Reserve name locks below the user OID range. Object locks for
        // reassignment and removal use the allocated extension OID.
        let slot = match name {
            "plpgsql" => None,
            "vector" => Some(Oid(1)),
            "uuid-ossp" => Some(Oid(2)),
            "pg_trgm" => Some(Oid(3)),
            "pgcrypto" => Some(Oid(4)),
            _ => return Ok(ExtensionDeclaration::Unavailable),
        };
        let w = self.writer();
        if w.read.lookup::<Extension>(Extension::NAME_INDEX, name.as_bytes())?.is_some() {
            return Ok(ExtensionDeclaration::Existing);
        }
        let slot = slot.ok_or(Error::InvalidCatalog)?;
        w.read.require_database(self.actor, Privileges::CREATE)?;
        let lock = LockObject {
            kind: ObjectLockKind::Extension,
            id: w.read.db.lock_key(slot)?,
        };
        self.tx.lock(lock, ObjectLockMode::AccessExclusive, false)?;
        // Another creator can commit while we wait. Recheck the name,
        // leaving unrelated uniqueness and storage errors untouched.
        let snapshot = self.tx.view()?;
        let current = self.catalog.local(snapshot.as_ref());
        if current.lookup::<Extension>(Extension::NAME_INDEX, name.as_bytes())?.is_some() {
            return Ok(ExtensionDeclaration::Existing);
        }
        w.change_owned(None, Some(&Extension {
            oid: w.oid()?,
            extname: name.into(),
            extowner: self.actor,
            extnamespace: crate::PG_CATALOG,
            extrelocatable: 0,
            extversion: "declaration-only".into(),
        }))?;
        Ok(ExtensionDeclaration::Declared)
    }
}
