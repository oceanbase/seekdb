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

    pub fn stage_create_database(&self, name: &str) -> Result<(), Error> {
        if self.catalog.database_exists(self.snapshot, name)? {
            return Err(Error::DatabaseExists);
        }
        let w = self.shared();
        w.create_database(DatabaseId(w.oid()?.0), name)
    }

    pub fn prepare_drop_database(&self, name: &str) -> Result<DatabaseDrop, Error> {
        if name == DEFAULT_DATABASE {
            return Err(Error::InvalidCatalog);
        }
        let shared = self.shared().read;
        let db = shared.database_by_name(name)?.ok_or(Error::DatabaseNotFound)?;
        let reader = shared.open_database(&db)?;
        let mut tablets = bootstrap::roots(reader.db);
        for class in reader
            .all::<Class>()?
            .iter()
            .filter(|c| c.oid >= Oid(FIRST))
        {
            match class.relkind.as_str() {
                "r" | "m" => tablets.extend(reader.open(class)?.tablets()),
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
