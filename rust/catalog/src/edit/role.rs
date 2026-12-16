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

pub(super) const SUPERUSER: Oid = Oid(10);

impl Reader<'_> {
    pub(crate) fn superuser(self, actor: Oid) -> Result<bool, Error> {
        Ok(actor == SUPERUSER || self.get::<Role>(actor)?.ok_or(Error::RoleNotFound)?.rolsuper != 0)
    }
}

impl ClusterEdit<'_> {
    pub fn create_role(&self, actor: Oid, name: &str, login: bool, superuser: bool) -> Result<(), Error> {
        if !self.shared().read.superuser(actor)? {
            return Err(Error::PermissionDenied("create role"));
        }
        check_name(name)?;
        let w = self.shared();
        if w.read.lookup::<Role>(Oid(2676), name.as_bytes())?.is_some() {
            return Err(Error::RoleExists(name.into()));
        }
        w.insert(&Role {
            oid: w.oid()?,
            rolname: name.into(),
            rolsuper: superuser.into(),
            rolcanlogin: login.into(),
        })
    }

    pub fn drop_role(&self, actor: Oid, name: &str) -> Result<bool, Error> {
        if !self.shared().read.superuser(actor)? {
            return Err(Error::PermissionDenied("drop role"));
        }
        let w = self.shared();
        let Some(role) = w.read.lookup::<Role>(Oid(2676), name.as_bytes())? else {
            return Ok(false);
        };
        if role.oid == SUPERUSER || role.oid == actor {
            return Err(Error::PermissionDenied("drop current user"));
        }
        if w.read
            .all::<SharedDependency>()?
            .iter()
            .any(|dep| dep.refclassid == Role::DEF.oid && dep.refobjid == role.oid)
        {
            return Err(Error::DependentObjects);
        }
        for row in w.read.all::<DbRoleSetting>()? {
            if row.setrole == role.oid {
                w.change(Some(&row), None)?;
            }
        }
        w.change(Some(&role), None)?;
        Ok(true)
    }
}

impl CatalogEdit<'_> {
    pub fn as_role(mut self, actor: Oid) -> Result<Self, Error> {
        if actor != SUPERUSER && self.writer().read.get::<Role>(actor)?.is_none() {
            return Err(Error::RoleNotFound);
        }
        self.actor = actor;
        Ok(self)
    }

    pub(super) fn superuser(&self) -> Result<bool, Error> {
        self.writer().read.superuser(self.actor)
    }

    pub(super) fn require_owner(&self, class: &Class) -> Result<(), Error> {
        if self.actor == class.relowner || self.superuser()? {
            return Ok(());
        }
        let kind = match class.relkind.as_str() {
            "v" => "view",
            "i" | "I" => "index",
            "S" => "sequence",
            _ => "table",
        };
        Err(Error::NotOwner(kind, class.relname.clone()))
    }

    pub fn change_owner(
        &self,
        name: TableName<'_>,
        expected: RelationVersion,
        to: &str,
    ) -> Result<(), Error> {
        let before =
            self.lock_alteration_root(name, expected, catalog_storage::ObjectLockMode::AccessExclusive)?;
        let w = self.writer();
        let owner = w.read.role_id(to)?;
        if self.actor != owner && !self.superuser()? {
            return Err(Error::PermissionDenied("change owner"));
        }
        if owner == before.relowner {
            return Ok(());
        }
        for entry in w.read.children::<IndexEntry>(Oid(2678), before.oid)? {
            let old = w.read.require::<Class>(entry.indexrelid)?;
            let new = Class {
                relowner: owner,
                ..old.clone()
            };
            w.change(Some(&old), Some(&new))?;
        }
        let mut after = Class {
            relowner: owner,
            ..before.clone()
        };
        if after.reltype != Oid::INVALID {
            let row = w.read.require::<TypeDefinition>(after.reltype)?;
            for id in [row.oid, row.typarray] {
                let old = w.read.require::<TypeDefinition>(id)?;
                let new = TypeDefinition { typowner: owner, ..old.clone() };
                w.change(Some(&old), Some(&new))?;
            }
        }
        w.transfer_acl(&before, &mut after)?;
        w.sync_toast_owner(&after)?;
        w.change_owner_dependency(Some(&before), Some(&after))?;
        w.change(Some(&before), Some(&after))
    }
}

impl Class {
    /// Index ownership follows the base relation. Bootstrap objects and
    /// objects owned by the pinned administrator need no removable edge.
    pub(crate) fn owner_dependency(&self, db: Oid) -> Option<SharedDependency> {
        if self.relowner == SUPERUSER || matches!(self.relkind.as_str(), "i" | "I" | "t") {
            return None;
        }
        Some(ownership(db, Class::DEF.oid, self.oid, self.relowner))
    }
}

impl Namespace {
    pub(crate) fn owner_dependency(&self, db: Oid) -> Option<SharedDependency> {
        (self.nspowner != SUPERUSER).then(|| ownership(db, Namespace::DEF.oid, self.oid, self.nspowner))
    }
}

fn ownership(db: Oid, classid: Oid, objid: Oid, owner: Oid) -> SharedDependency {
    SharedDependency {
        _key: (i64::from(db) << 32) | i64::from(objid),
        dbid: db,
        classid,
        objid,
        refclassid: Role::DEF.oid,
        refobjid: owner,
        deptype: "o".into(),
    }
}

impl Writer<'_> {
    pub(super) fn change_owner_dependency(
        self,
        old: Option<&Class>,
        new: Option<&Class>,
    ) -> Result<(), Error> {
        let edge = |row: &Class| row.owner_dependency(Oid(self.read.db.0));
        let before = old.and_then(edge);
        let after = new.and_then(edge);
        if before != after {
            self.change(before.as_ref(), after.as_ref())?;
        }
        Ok(())
    }
}
