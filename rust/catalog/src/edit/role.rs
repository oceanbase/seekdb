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

impl Role {
    pub(crate) const READ_ALL_DATA: Oid = Oid(6181);
    pub(crate) const WRITE_ALL_DATA: Oid = Oid(6182);
    pub(crate) const MAINTAIN: Oid = Oid(6337);
    pub(crate) const BUILTINS: &'static [(Oid, &'static str)] = &[
        (Oid(3374), "pg_read_all_settings"),
        (Oid(3375), "pg_read_all_stats"),
        (Self::READ_ALL_DATA, "pg_read_all_data"),
        (Self::WRITE_ALL_DATA, "pg_write_all_data"),
        (Self::MAINTAIN, "pg_maintain"),
    ];
}

impl Reader<'_> {
    pub(crate) fn superuser(self, actor: Oid) -> Result<bool, Error> {
        Ok(actor == SUPERUSER
            || self
                .get::<Role>(actor)?
                .ok_or(Error::RoleNotFound)?
                .rolsuper
                != 0)
    }
}

#[derive(Default, Clone, Copy)]
pub struct RoleOptions {
    pub login: Option<bool>,
    pub inherit: Option<bool>,
    pub superuser: Option<bool>,
}

pub struct RoleDefinition<'a> {
    pub name: &'a str,
    pub options: RoleOptions,
    pub admins: Vec<&'a str>,
    pub members: Vec<&'a str>,
    pub parents: Vec<&'a str>,
}

impl ClusterEdit<'_> {
    pub fn create_role(&self, actor: Oid, definition: RoleDefinition<'_>) -> Result<(), Error> {
        let RoleDefinition {
            name,
            options,
            admins,
            members,
            parents,
        } = definition;
        if !self.shared().read.superuser(actor)? {
            return Err(Error::PermissionDenied("create role"));
        }
        check_name(name)?;
        let w = self.shared();
        if w.read.lookup::<Role>(Oid(2676), name.as_bytes())?.is_some() {
            return Err(Error::RoleExists(name.into()));
        }
        let role = Role {
            oid: w.oid()?,
            rolname: name.into(),
            rolsuper: options.superuser.unwrap_or(false).into(),
            rolinherit: options.inherit.unwrap_or(true).into(),
            rolcanlogin: options.login.unwrap_or(false).into(),
        };
        w.insert(&role)?;
        w.initial_members(&role, &admins, &members, &parents)
    }

    pub fn alter_role(&self, actor: Oid, name: &str, options: RoleOptions) -> Result<(), Error> {
        let w = self.shared();
        let before = w.read.require::<Role>(w.read.role_id(name)?)?;
        if before.oid < Oid(FIRST) || !w.read.superuser(actor)? {
            return Err(Error::PermissionDenied("alter role"));
        }
        let mut after = before.clone();
        if let Some(value) = options.login {
            after.rolcanlogin = value.into();
        }
        if let Some(value) = options.inherit {
            after.rolinherit = value.into();
        }
        if let Some(value) = options.superuser {
            after.rolsuper = value.into();
        }
        if before != after {
            w.change(Some(&before), Some(&after))?;
        }
        Ok(())
    }

    pub fn drop_roles<'a>(
        &self,
        actor: Oid,
        session: Oid,
        names: &[&'a str],
        if_exists: bool,
        database: Oid,
        path: crate::SearchPath<'_>,
    ) -> Result<Vec<&'a str>, Error> {
        let w = self.shared();
        let read = w.read;
        if !read.superuser(actor)? {
            return Err(Error::PermissionDenied("drop role"));
        }
        let mut missing = Vec::new();
        let mut dropping = std::collections::BTreeSet::new();
        let mut roles = Vec::new();
        for &name in names {
            let Some(role) = read.lookup::<Role>(Oid(2676), name.as_bytes())? else {
                if !if_exists {
                    return Err(Error::MissingMember("role", name.into()));
                }
                missing.push(name);
                continue;
            };
            if role.oid == SUPERUSER || role.oid == actor || role.oid == session {
                return Err(Error::PermissionDenied("drop current user"));
            }
            if role.oid < Oid(FIRST) {
                return Err(Error::PinnedRole(name.into()));
            }
            if dropping.insert(role.oid) {
                roles.push(role);
            }
        }
        // A role or a member can disappear with its memberships. A grantor
        // can disappear only if all of its grants are removed in this command.
        let mut removing = std::collections::BTreeMap::new();
        for &id in &dropping {
            for index in [Oid(2694), Oid(2695)] {
                for row in read.children::<Membership>(index, id)? {
                    removing.insert(row.oid, row);
                }
            }
        }
        let deps = read.all::<SharedDependency>()?;
        for role in &roles {
            let mut details = Vec::new();
            let mut remote = std::collections::BTreeMap::<Oid, usize>::new();
            for edge in deps
                .iter()
                .filter(|d| d.refclassid == Role::DEF.oid && d.refobjid == role.oid)
            {
                if edge.classid == Membership::DEF.oid && removing.contains_key(&edge.objid) {
                    continue;
                }
                if edge.dbid != Oid::INVALID && edge.dbid != database {
                    *remote.entry(edge.dbid).or_default() += 1;
                } else {
                    details.push((edge.objid, read.describe_role_dependency(edge, path)?));
                }
            }
            for (id, count) in remote {
                let db = read.require::<Database>(id)?;
                let kind = if count == 1 { "object" } else { "objects" };
                details.push((
                    Oid(u32::MAX),
                    format!("{count} {kind} in database {}", db.datname),
                ));
            }
            if !details.is_empty() {
                details.sort_by_key(|(id, _)| *id);
                return Err(Error::RoleDependencies(
                    role.rolname.clone(),
                    details
                        .into_iter()
                        .map(|(_, text)| text)
                        .collect::<Vec<_>>()
                        .join("\n"),
                ));
            }
        }
        for row in removing.values() {
            w.remove_membership(row)?;
        }
        for row in read.all::<DbRoleSetting>()? {
            if dropping.contains(&row.setrole) {
                w.remove(&row)?;
            }
        }
        for role in &roles {
            w.remove(role)?;
        }
        Ok(missing)
    }
}

impl Reader<'_> {
    fn describe_role_dependency(
        self,
        edge: &SharedDependency,
        path: crate::SearchPath<'_>,
    ) -> Result<String, Error> {
        if edge.classid == Membership::DEF.oid {
            let row = self.require::<Membership>(edge.objid)?;
            let member = self.require::<Role>(row.member)?;
            let role = self.require::<Role>(row.roleid)?;
            return Ok(format!(
                "privileges for membership of role {} in role {}",
                member.rolname, role.rolname
            ));
        }
        let db = self.require::<Database>(edge.dbid)?;
        let local = self.database(&db.datname)?;
        let object = if edge.classid == Namespace::DEF.oid {
            format!("schema {}", local.require::<Namespace>(edge.objid)?.nspname)
        } else {
            let class = local.require::<Class>(edge.objid)?;
            let kind = match class.relkind.as_str() {
                "S" => "sequence",
                "v" => "view",
                "c" => "type",
                _ => "table",
            };
            format!(
                "{kind} {}",
                local
                    .resolver()
                    .with_search_path(path)
                    .relation_label(class.oid)?
                    .unwrap_or(class.relname)
            )
        };
        let reason = if edge.deptype == "a" {
            "privileges for"
        } else {
            "owner of"
        };
        Ok(format!("{reason} {object}"))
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
        if self.actor == class.relowner
            || self.superuser()?
            || self.writer().read.inherits(self.actor, class.relowner)?
        {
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
        let before = self.lock_alteration_root(
            name,
            expected,
            catalog_storage::ObjectLockMode::AccessExclusive,
        )?;
        let w = self.writer();
        let owner = w.read.role_id(to)?;
        if owner == before.relowner {
            return Ok(());
        }
        if !w.read.role_privilege(self.actor, owner, "SET")? {
            return Err(Error::CannotSetRole(to.into()));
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
                let new = TypeDefinition {
                    typowner: owner,
                    ..old.clone()
                };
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
        (self.nspowner != SUPERUSER)
            .then(|| ownership(db, Namespace::DEF.oid, self.oid, self.nspowner))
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
