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
use engine::ObjectLockMode;

impl CatalogEdit<'_> {
    pub(super) fn lock_namespace(
        &self,
        r: Reader<'_>,
        name: &str,
        exclusive: bool,
    ) -> Result<Namespace, Error> {
        let ns = r
            .lookup::<Namespace>(Oid(2684), name.as_bytes())?
            .ok_or(Error::SchemaNotFound)?;
        if ns.oid < Oid(FIRST) {
            if exclusive || ns.oid != Oid(2200) {
                return Err(Error::ProtectedSchema);
            }
            return Ok(ns);
        }
        let object = engine::LockObject {
            kind: engine::ObjectLockKind::Namespace,
            id: r.db.lock_key(ns.oid)?,
        };
        let mode = if exclusive {
            ObjectLockMode::AccessExclusive
        } else {
            ObjectLockMode::AccessShare
        };
        self.catalog
            .engine
            .lock_object(self.tx, object, mode, false)?;
        let current = self.catalog.engine.catalog_snapshot(self.tx)?;
        let latest = Reader {
            snapshot: &current,
            ..r
        };
        if latest.get::<Namespace>(ns.oid)?.as_ref() != Some(&ns) {
            return Err(Error::SchemaNotFound);
        }
        if exclusive && current.version() != r.snapshot.version() {
            // An earlier member transaction could have committed while we waited.
            let address = ObjectAddress::namespace(ns.oid);
            if r.incoming(address)? != latest.incoming(address)? {
                return Err(Error::Transaction(engine::TransactionError::Outcome(
                    error::transaction::Failure::StaleSchema,
                )));
            }
        }
        Ok(ns)
    }

    pub fn create_schema(&self, name: &str, if_absent: bool) -> Result<(), Error> {
        check_name(name)?;
        let w = self.writer();
        if w.read.namespace(name)?.is_some() {
            return if if_absent {
                Ok(())
            } else {
                Err(Error::SchemaExists)
            };
        }
        if name.starts_with("pg_") {
            return Err(Error::ProtectedSchema);
        }
        w.insert(&Namespace {
            oid: w.oid()?,
            nspname: name.into(),
            nspowner: Oid(10),
        })
    }

    pub fn rename_schema(&self, name: &str, dest: &str) -> Result<(), Error> {
        check_name(dest)?;
        let w = self.writer();
        let old = self.lock_namespace(w.read, name, true)?;
        if dest.starts_with("pg_") {
            return Err(Error::ProtectedSchema);
        }
        if w.read.namespace(dest)?.is_some() {
            return Err(Error::SchemaExists);
        }
        let new = Namespace {
            nspname: dest.into(),
            ..old.clone()
        };
        w.change(Some(&old), Some(&new))
    }

    pub fn index_owner(&self, name: TableName<'_>) -> Result<(String, ObjectAddress), Error> {
        let r = self.writer().read;
        let ns = self.lock_namespace(r, name.schema, false)?;
        let class = r.class(name.table, ns.oid)?.ok_or(Error::IndexNotFound)?;
        if class.relkind != "i" {
            return Err(Error::WrongObjectType);
        }
        let index = r.require::<IndexEntry>(class.oid)?;
        Ok((
            r.require::<Class>(index.indrelid)?.relname,
            ObjectAddress::relation(class.oid),
        ))
    }
}
