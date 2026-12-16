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
        let db = self
            .shared()
            .read
            .lookup::<Database>(Oid(2671), name.as_bytes())?
            .ok_or(Error::DatabaseNotFound)?;
        let reader = self.shared().read.database(name)?;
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
