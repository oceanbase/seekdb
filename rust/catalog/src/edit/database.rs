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
    fn check_createdb(self, actor: Oid, action: &'static str) -> Result<(), Error> {
        if self.get::<Role>(actor)?.is_some_and(|r| r.rolsuper != 0 || r.rolcreatedb != 0) {
            Ok(())
        } else {
            Err(Error::PermissionDenied(action))
        }
    }

    fn check_database_owner(self, actor: Oid, db: &Database) -> Result<(), Error> {
        if !self.superuser(actor)? && !self.inherits(actor, db.datdba)? {
            return Err(Error::NotOwner("database", db.datname.clone()));
        }
        Ok(())
    }

    fn check_set_owner(self, actor: Oid, owner: Oid, name: &str) -> Result<(), Error> {
        if !self.role_privilege(actor, owner, "SET")? {
            return Err(Error::CannotSetRole(name.into()));
        }
        Ok(())
    }

    fn database_for_drop(self, actor: Oid, name: &str) -> Result<Option<Database>, Error> {
        let db = self.database_by_name(name)?;
        if let Some(db) = &db {
            self.check_database_owner(actor, db)?;
        }
        Ok(db)
    }
}

impl Writer<'_> {
    // As in shdepLockAndCheckObject, recheck the original OID after waiting,
    // never a replacement with the same name. The bootstrap owner is pinned.
    pub(crate) fn pin_database_owner(self, owner: Oid) -> Result<(), Error> {
        if owner != role::SUPERUSER {
            ClusterCatalog.edit(self.tx, self.read.snapshot)
                .lock_role(owner, catalog_storage::ObjectLockMode::AccessShare)?;
            let snapshot = self.tx.view()?;
            ClusterCatalog.shared(snapshot.as_ref()).get::<Role>(owner)?.ok_or(Error::RoleNotFound)?;
        }
        Ok(())
    }

    // A concurrent owner or ACL update must not be overwritten with a stale
    // copy of pg_database. Check the selected tuple's version after waiting,
    // even if a second update restored its original values.
    pub(super) fn lock_database_row(self, oid: Oid) -> Result<(), Error> {
        use catalog_storage::RowLockResult;
        let key = row_store::key(i64::from(oid));
        match self.tx.lock_row(Database::DEF.tablet(GLOBAL), &key, self.read.snapshot.version())? {
            RowLockResult::Locked => Ok(()),
            RowLockResult::Updated => Err(Error::DatabaseUpdated),
            RowLockResult::Deleted => Err(Error::DatabaseDeleted),
        }
    }

    // Both ALTER DATABASE and REASSIGN OWNED check the executor's CREATEDB
    // attribute, even when the new owner is a NOLOGIN / NOCREATEDB role.
    pub(super) fn transfer_database(self, actor: Oid, db: Database, owner: Oid) -> Result<(), Error> {
        self.read.check_createdb(actor, "change owner of database")?;
        self.lock_database_row(db.oid)?;
        let mut after = db.clone();
        after.datdba = owner;
        self.transfer_acl(&db, &mut after)?;
        self.change(Some(&db), Some(&after))?;
        self.pin_database_owner(owner)?;
        let edge = self.read.require::<SharedDependency>(i64::from(db.oid))?;
        let next = SharedDependency { refobjid: owner, ..edge.clone() };
        self.change(Some(&edge), Some(&next))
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
    pub fn stage_create_database(&self, actor: Oid, name: &str, owner: Option<&str>) -> Result<(), Error> {
        let w = self.shared();
        let id = match owner {
            Some(name) => w.read.role_id(name)?,
            None => actor,
        };
        w.read.check_createdb(actor, "create database")?;
        if let Some(name) = owner {
            w.read.check_set_owner(actor, id, name)?;
        }
        if self.catalog.database_exists(self.snapshot, name)? {
            return Err(Error::DatabaseExists);
        }
        w.create_database(DatabaseId(w.oid()?.0), name, id)
    }

    pub fn alter_database_owner(&self, actor: Oid, name: &str, to: &str) -> Result<(), Error> {
        let w = self.shared();
        let owner = w.read.role_id(to)?;
        let db = w.read.database_by_name(name)?.ok_or(Error::DatabaseNotFound)?;
        // ALTER DATABASE accepts a redundant assignment before checking rights.
        if db.datdba == owner {
            return Ok(());
        }
        w.read.check_database_owner(actor, &db)?;
        w.read.check_set_owner(actor, owner, to)?;
        w.transfer_database(actor, db, owner)
    }

    pub fn prepare_drop_database(&self, actor: Oid, name: &str) -> Result<DatabaseDrop, Error> {
        if name == DEFAULT_DATABASE {
            return Err(Error::InvalidCatalog);
        }
        let shared = self.shared().read;
        let db = shared.database_for_drop(actor, name)?.ok_or(Error::DatabaseNotFound)?;
        self.shared().lock_database_row(db.oid)?;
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
