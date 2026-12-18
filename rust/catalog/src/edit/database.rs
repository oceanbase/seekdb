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

pub struct DatabaseDrop {
    db: Database,
    tablets: Vec<TabletId>,
}

impl DatabaseDrop {
    pub fn tablets(&self) -> &[TabletId] {
        &self.tablets
    }
}

impl Reader<'_> {
    fn database_for_drop(self, actor: Oid, name: &str) -> Result<Option<Database>, Error> {
        let db = self.database_by_name(name)?;
        if let Some(db) = &db {
            if !self.superuser(actor)? && !self.inherits(actor, db.datdba)? {
                return Err(Error::NotOwner("database", name.into()));
            }
        }
        Ok(db)
    }
}

impl ClusterCatalog {
    // Check access before session admission. The locked lookup below handles
    // missing databases (including IF EXISTS) and rechecks ownership.
    pub fn check_drop_database(&self, snapshot: &dyn View, actor: Oid, name: &str) -> Result<(), Error> {
        self.shared(snapshot).database_for_drop(actor, name).map(|_| ())
    }
}

impl ClusterEdit<'_> {
    pub fn stage_create_database(&self, actor: Oid, name: &str) -> Result<(), Error> {
        // Check the effective role's committed attributes before waiting for
        // a concurrent DROP ROLE. Membership does not confer CREATEDB.
        let role = self.shared().read.get::<Role>(actor)?;
        if !role.is_some_and(|r| r.rolsuper != 0 || r.rolcreatedb != 0) {
            return Err(Error::PermissionDenied("create database"));
        }
        // Report an existing name before waiting on the owner, then check
        // again below in case another creator committed during the wait.
        if self.catalog.database_exists(self.snapshot, name)? {
            return Err(Error::DatabaseExists);
        }
        // Pin the owner through publication of its shared dependency. An
        // attribute update may proceed, but DROP ROLE must wait (or win).
        self.lock_role(actor, catalog_storage::ObjectLockMode::AccessShare)?;
        let snapshot = self.tx.view()?;
        let current = self.catalog.edit(self.tx, snapshot.as_ref());
        let w = current.shared();
        w.read.get::<Role>(actor)?.ok_or(Error::RoleNotFound)?;
        if self.catalog.database_exists(snapshot.as_ref(), name)? {
            return Err(Error::DatabaseExists);
        }
        w.create_database(DatabaseId(w.oid()?.0), name, actor)
    }

    pub fn prepare_drop_database(&self, actor: Oid, name: &str) -> Result<DatabaseDrop, Error> {
        if name == DEFAULT_DATABASE {
            return Err(Error::InvalidCatalog);
        }
        let shared = self.shared().read;
        let db = shared.database_for_drop(actor, name)?.ok_or(Error::DatabaseNotFound)?;
        let reader = shared.open_database(&db)?;
        let mut tablets = bootstrap::roots(reader.db);
        for class in reader
            .all::<Class>()?
            .iter()
            .filter(|c| c.oid >= Oid(FIRST))
        {
            match class.relkind.as_str() {
                "r" => tablets.extend(reader.open(class)?.tablets()),
                "S" => tablets.push(class.root(reader.db)?),
                _ => {}
            }
        }
        Ok(DatabaseDrop { db, tablets })
    }
    pub fn stage_drop_database(&self, drop: DatabaseDrop) -> Result<(), Error> {
        let w = self.shared();
        for row in w.read.all::<DbRoleSetting>()? {
            if row.setdatabase == drop.db.oid { w.remove(&row)?; }
        }
        for dep in w.read.all::<SharedDependency>()? {
            if dep.dbid == drop.db.oid { w.remove(&dep)?; }
        }
        w.remove_acl(&drop.db)?;
        w.remove(&w.read.require::<SharedDependency>(i64::from(drop.db.oid))?)?;
        w.remove(&drop.db)
    }
}
