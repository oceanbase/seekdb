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
}

impl Writer<'_> {
    // A concurrent owner or ACL update must not be overwritten with a stale
    // copy of pg_database. Check the selected tuple's version after waiting,
    // even if a second update restored its original values.
    pub(super) fn lock_database_row(self, oid: Oid) -> Result<(), Error> {
        self.lock_catalog_row(Database::DEF.tablet(GLOBAL), oid)
    }

    // REASSIGN OWNED requires CREATEDB on the executor, not on the recipient.
    pub(super) fn transfer_database(self, actor: Oid, db: Database, owner: Oid) -> Result<(), Error> {
        self.read.check_createdb(actor, "change owner of database")?;
        self.lock_database_row(db.oid)?;
        let mut after = db.clone();
        after.datdba = owner;
        self.transfer_acl(&db, &mut after)?;
        self.change(Some(&db), Some(&after))?;
        self.pin_owner(owner)?;
        let edge = self.read.require::<SharedDependency>(i64::from(db.oid))?;
        let next = SharedDependency { refobjid: owner, ..edge.clone() };
        self.change(Some(&edge), Some(&next))
    }
}

impl CatalogEdit<'_> {
    fn owned_database(&self, name: &str) -> Result<Database, Error> {
        let read = self.writer().read;
        let db = read.database_by_name(name)?
            .ok_or_else(|| Error::MissingMember("database", name.into()))?;
        if !read.role_privilege(self.actor, db.datdba, "USAGE")? {
            return Err(Error::NotOwner("database", name.into()));
        }
        Ok(db)
    }

    pub fn rename_database(&self, name: &str, dest: &str) -> Result<(), Error> {
        check_name(dest)?;
        let db = self.owned_database(name)?;
        let writer = self.writer();
        writer.read.check_createdb(self.actor, "rename database")?;
        writer.lock_database_row(db.oid)?;
        if writer.read.database_by_name(dest)?.is_some() {
            return Err(Error::DatabaseExists);
        }
        let after = Database { datname: dest.into(), ..db.clone() };
        writer.change(Some(&db), Some(&after))
    }

    pub fn set_database_limit(&self, name: &str, limit: i32) -> Result<(), Error> {
        if limit < -1 {
            return Err(Error::InvalidCatalog);
        }
        let db = self.owned_database(name)?;
        let writer = self.writer();
        writer.lock_database_row(db.oid)?;
        let after = Database { datconnlimit: limit.into(), ..db.clone() };
        writer.change(Some(&db), Some(&after))
    }

    pub fn change_database_owner(&self, name: &str, to: &str) -> Result<(), Error> {
        let writer = self.writer();
        let read = writer.read;
        let owner = read.role_id(to)?;
        let db = read.database_by_name(name)?
            .ok_or_else(|| Error::MissingMember("database", name.into()))?;
        if owner == db.datdba {
            return Ok(());
        }
        if !read.role_privilege(self.actor, db.datdba, "USAGE")? {
            return Err(Error::NotOwner("database", name.into()));
        }
        if !read.role_privilege(self.actor, owner, "SET")? {
            return Err(Error::CannotSetRole(to.into()));
        }
        writer.transfer_database(self.actor, db, owner)
    }
}

impl ClusterEdit<'_> {
    pub fn create_tablespace(&self, actor: Oid, name: &str) -> Result<(), Error> {
        check_name(name)?;
        let w = self.shared();
        if !w.read.superuser(actor)? {
            return Err(Error::PermissionDenied("create tablespace"));
        }
        if w.read.lookup::<Tablespace>(Oid(2698), name.as_bytes())?.is_some() {
            return Err(Error::MemberExists("tablespace", name.into()));
        }
        let oid = w.oid()?;
        w.insert(&Tablespace {
            oid,
            spcname: name.into(),
            spcowner: actor,
            spcacl: None,
            spcoptions: None,
        })?;
        w.insert(&SharedDependency {
            _key: oid.into(),
            dbid: Oid::INVALID,
            classid: Tablespace::DEF.oid,
            objid: oid,
            objsubid: 0,
            refclassid: Role::DEF.oid,
            refobjid: actor,
            deptype: "o".into(),
        })
    }

    pub fn drop_tablespace(&self, actor: Oid, name: &str) -> Result<bool, Error> {
        let w = self.shared();
        let Some(space) = w.read.lookup::<Tablespace>(Oid(2698), name.as_bytes())? else {
            return Ok(false);
        };
        if actor != space.spcowner && !w.read.superuser(actor)? {
            return Err(Error::NotOwner("tablespace", name.into()));
        }
        if space.oid < Oid(FIRST) {
            return Err(Error::RelationPermission("tablespace", name.into()));
        }
        w.remove(&w.read.require::<SharedDependency>(i64::from(space.oid))?)?;
        w.remove(&space)?;
        Ok(true)
    }

    pub fn stage_create_database(&self, actor: Oid, name: &str) -> Result<(), Error> {
        let w = self.shared();
        // CREATEDB belongs to the effective role and is never inherited.
        w.read.check_createdb(actor, "create database")?;
        if self.catalog.database_exists(self.snapshot, name)? {
            return Err(Error::DatabaseExists);
        }
        w.create_database(DatabaseId(w.oid()?.0), name, actor)
    }

    pub fn prepare_drop_database(&self, name: &str) -> Result<DatabaseDrop, Error> {
        if name == DEFAULT_DATABASE {
            return Err(Error::InvalidCatalog);
        }
        let shared = self.shared().read;
        let db = shared.database_by_name(name)?.ok_or(Error::DatabaseNotFound)?;
        self.shared().lock_database_row(db.oid)?;
        let reader = shared.open_database(&db)?;
        let mut tablets = bootstrap::roots(reader.db);
        for class in reader
            .all::<Class>()?
            .iter()
            .filter(|c| c.oid >= Oid(FIRST))
        {
            if matches!(class.relkind.as_str(), "r" | "m") {
                tablets.extend(reader.open(class)?.tablets());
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

#[test]
fn createdb_checks_the_actor_before_the_database_name() -> error::Result<()> {
    let dir = tempfile::tempdir().unwrap();
    let engine = crate::races::store(dir.path());
    let tx = engine.begin(engine::Isolation::ReadCommitted, false)?;
    let changes = engine.catalog_transaction(&tx);
    let snapshot = engine.snapshot(None)?;
    let catalog = ClusterCatalog.edit(&changes, &snapshot);
    let actor = catalog.shared().read.role_id("pg_read_all_data")?;
    for name in [DEFAULT_DATABASE, "new_db"] {
        assert!(matches!(
            catalog.stage_create_database(actor, name),
            Err(Error::PermissionDenied("create database"))
        ));
    }
    engine.abort(&tx)?;
    Ok(())
}

#[test]
fn createdb_records_the_effective_owner_and_dependency() -> error::Result<()> {
    let dir = tempfile::tempdir().unwrap();
    let engine = crate::races::store(dir.path());
    let tx = engine.begin(engine::Isolation::ReadCommitted, false)?;
    ClusterCatalog.edit(&engine.catalog_transaction(&tx), &engine.snapshot(None)?)
        .create_role(role::SUPERUSER, RoleDefinition {
            name: "builder",
            self_grant: Default::default(),
            options: RoleOptions { createdb: Some(true), ..RoleOptions::default() },
            admins: vec![],
            members: vec![],
            parents: vec![],
        })?;
    engine.commit(&tx)?;

    let snapshot = engine.snapshot(None)?;
    let actor = ClusterCatalog.shared(&snapshot).role_id("builder")?;
    let tx = engine.begin(engine::Isolation::ReadCommitted, false)?;
    ClusterCatalog.edit(&engine.catalog_transaction(&tx), &snapshot)
        .stage_create_database(actor, "new_db")?;
    engine.commit(&tx)?;

    let snapshot = engine.snapshot(None)?;
    let read = ClusterCatalog.shared(&snapshot);
    let db = read.database_by_name("new_db")?.unwrap();
    assert_eq!(db.datdba, actor);
    let dependency = read.require::<SharedDependency>(i64::from(db.oid))?;
    assert_eq!(dependency.refobjid, actor);
    assert_eq!(dependency.deptype, "o");
    Ok(())
}
