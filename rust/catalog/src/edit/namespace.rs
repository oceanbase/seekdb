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
use catalog_storage::ObjectLockMode;

impl CatalogEdit<'_> {
    // The catalog namespace is permanent. Superusers may move user
    // relations into it, but never acquire a DDL target on a built-in.
    pub(super) fn relation_namespace(&self, r: Reader<'_>, schema: &str) -> Result<Oid, Error> {
        if schema == "pg_catalog" && self.superuser()? {
            return Ok(Oid(11));
        }
        Ok(self.lock_namespace(r, schema, false)?.oid)
    }

    pub(super) fn relation_target(&self, r: Reader<'_>, name: TableName<'_>) -> Result<Option<Class>, Error> {
        let ns = self.relation_namespace(r, name.schema)?;
        let class = r.class(name.table, ns)?;
        if class.as_ref().is_some_and(|c| c.oid < Oid(FIRST)) {
            return Err(Error::ProtectedSchema);
        }
        Ok(class)
    }

    pub(super) fn creation_namespace(&self, r: Reader<'_>, schema: &str) -> Result<Namespace, Error> {
        let ns = self.lock_namespace(r, schema, false)?;
        self.require_schema_create(ns.oid, schema)?;
        Ok(ns)
    }

    pub(super) fn require_schema_create(&self, ns: Oid, name: &str) -> Result<(), Error> {
        if !self.writer().read.schema_access(self.actor, ns, sql_types::postgres::acl::Privileges::CREATE)? {
            return Err(Error::RelationPermission("schema", name.into()));
        }
        Ok(())
    }

    pub(super) fn lock_namespace(
        &self,
        r: Reader<'_>,
        name: &str,
        exclusive: bool,
    ) -> Result<Namespace, Error> {
        let ns = r
            .namespace_by_name(name)?
            .ok_or(Error::SchemaNotFound)?;
        if ns.oid < Oid(FIRST) {
            if exclusive || ns.oid != Oid(2200) {
                return Err(Error::ProtectedSchema);
            }
            return Ok(ns);
        }
        if exclusive && !r.role_privilege(self.actor, ns.nspowner, "USAGE")? {
            return Err(Error::NotOwner("schema", ns.nspname));
        }
        let object = catalog_storage::LockObject {
            kind: catalog_storage::ObjectLockKind::Namespace,
            id: r.db.lock_key(ns.oid)?,
        };
        let mode = if exclusive {
            ObjectLockMode::AccessExclusive
        } else {
            ObjectLockMode::AccessShare
        };
        self.tx.lock(object, mode, false)?;
        let current = self.tx.view()?;
        let latest = Reader {
            snapshot: current.as_ref(),
            ..r
        };
        if latest.get::<Namespace>(ns.oid)?.as_ref() != Some(&ns) {
            return Err(Error::SchemaNotFound);
        }
        if exclusive && current.version() != r.snapshot.version() {
            // An earlier member transaction could have committed while we waited.
            let address = ObjectAddress::namespace(ns.oid);
            if r.incoming(address)? != latest.incoming(address)? {
                return Err(Error::Transaction(error::transaction::Failure::StaleSchema));
            }
        }
        Ok(ns)
    }

    pub fn create_schema(&self, name: &str, if_absent: bool) -> Result<(), Error> {
        if name.starts_with("pg_") {
            return Err(Error::ProtectedSchema);
        }
        self.insert_namespace(name, if_absent)
    }

    pub fn ensure_temporary_namespace(&self, namespace: &TemporaryNamespace) -> Result<(), Error> {
        self.insert_namespace(namespace.name(), true)
    }

    fn insert_namespace(&self, name: &str, if_absent: bool) -> Result<(), Error> {
        check_name(name)?;
        let w = self.writer();
        if w.read.namespace(name)?.is_some() {
            return if if_absent {
                Ok(())
            } else {
                Err(Error::SchemaExists)
            };
        }
        let namespace = Namespace {
            oid: w.oid()?,
            nspname: name.into(),
            nspacl: None,
            nspowner: if temporary_schema(name) { role::SUPERUSER } else { self.actor },
        };
        if temporary_schema(name) {
            w.read.require_database(self.actor, sql_types::postgres::acl::Privileges::TEMPORARY)?;
            w.insert(&namespace)
        } else {
            w.insert_with_defaults(&namespace, Oid::INVALID)
        }
    }

    pub fn rename_schema(&self, name: &str, dest: &str) -> Result<(), Error> {
        check_name(dest)?;
        let w = self.writer();
        let old = self.lock_namespace(w.read, name, true)?;
        w.read.require_database(self.actor, sql_types::postgres::acl::Privileges::CREATE)?;
        if temporary_schema(name) || dest.starts_with("pg_") {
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

    pub fn index_build_lock(&self, table: Oid) -> Result<catalog_storage::LockObject, Error> {
        Ok(catalog_storage::LockObject {
            kind: catalog_storage::ObjectLockKind::Table,
            id: self.catalog.db.relation_lock(table)?,
        })
    }

    pub fn concurrent_index_drop(&self, index: ObjectAddress) -> Result<bool, Error> {
        let target = self.writer().read.require::<Class>(index.object_id)?;
        // Temporary indexes have no other users to wait for.
        if target.relpersistence == "t" {
            return Ok(false);
        }
        if target.relkind == "I" {
            return Err(Error::ConcurrentPartitionIndexDrop(target.relname));
        }
        Ok(true)
    }

    pub fn lock_concurrent_index_drop(&self, owner: TableName<'_>, index: ObjectAddress) -> Result<TableEdit, Error> {
        use catalog_storage::ObjectLockMode;
        let edit = self.lock_table(owner, ObjectLockMode::ShareUpdateExclusive)?;
        let table = edit.table().oid;
        let target = self.writer().read.require::<IndexEntry>(index.object_id)?;
        if target.indrelid != table {
            return Err(Error::IndexNotFound);
        }
        self.tx.wait_for_relation_holders(
            self.catalog.db.relation_lock(table)?, ObjectLockMode::AccessExclusive,
        )?;
        // Storage revises the base tablet and retires its index atomically.
        // Serialize that final publication against new writers, not readers.
        self.catalog.lock_relation(self.tx, table, ObjectLockMode::Exclusive, false)?;
        Ok(edit)
    }

    pub fn lock_reindex(&self, name: TableName<'_>, concurrent: bool) -> Result<(TableEdit, Option<Oid>), Error> {
        let (_, address) = self.index_owner(name)?;
        let edit = self.lock_index_table(address.object_id, concurrent)?;
        let secondary = !self.writer().read.clustered_index(address.object_id)?;
        Ok((edit, secondary.then_some(address.object_id)))
    }

    pub fn lock_index_table(&self, id: Oid, concurrent: bool) -> Result<TableEdit, Error> {
        use catalog_storage::ObjectLockMode;
        let r = self.writer().read;
        let entry = r.get::<IndexEntry>(id)?.ok_or(Error::IndexNotFound)?;
        let table = r.require::<Class>(entry.indrelid)?;
        let schema = r.require::<Namespace>(table.relnamespace)?;
        let mode = if concurrent { ObjectLockMode::ShareUpdateExclusive } else { ObjectLockMode::AccessExclusive };
        let edit = self.lock_table(TableName { schema: &schema.nspname, table: &table.relname }, mode)?;
        if edit.table.oid != table.oid
            || (!edit.table.indexes.iter().any(|index| index.oid == id) && !r.clustered_index(id)?)
        {
            return Err(Error::IndexNotFound);
        }
        Ok(edit)
    }

    pub fn publish_rebuilt_index(&self, id: Oid) -> Result<(), Error> {
        let w = self.writer();
        let before = w.read.require::<IndexEntry>(id)?;
        if before.indisready == 0 {
            let mut next = before.clone();
            next.indisready = 1;
            next.indisvalid = 1;
            w.change(Some(&before), Some(&next))?;
        }
        Ok(())
    }

    pub fn index_owner(&self, name: TableName<'_>) -> Result<(String, ObjectAddress), Error> {
        let r = self.writer().read;
        let class = self.relation_target(r, name)?.ok_or(Error::IndexNotFound)?;
        if !matches!(class.relkind.as_str(), "i" | "I") {
            return Err(Error::WrongObjectType);
        }
        let index = r.require::<IndexEntry>(class.oid)?;
        Ok((
            r.require::<Class>(index.indrelid)?.relname,
            ObjectAddress::relation(class.oid),
        ))
    }
}
