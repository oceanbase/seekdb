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

pub(super) const SUPERUSER: Oid = ClusterCatalog::BOOTSTRAP_ROLE;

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

impl Writer<'_> {
    pub(super) fn lock_role_object(self, oid: Oid, mode: catalog_storage::ObjectLockMode) -> Result<(), Error> {
        self.tx.lock(catalog_storage::LockObject {
            kind: catalog_storage::ObjectLockKind::Role,
            id: GLOBAL.lock_key(oid)?,
        }, mode, false)?;
        Ok(())
    }

    /// Keep a removable role alive until its new dependency commits.
    pub(super) fn pin_role(self, oid: Oid) -> Result<(), Error> {
        if oid < Oid(FIRST) {
            return Ok(());
        }
        self.lock_role_object(oid, catalog_storage::ObjectLockMode::AccessShare)?;
        let current = self.tx.view()?;
        if ClusterCatalog.shared(current.as_ref()).get::<Role>(oid)?.is_none() {
            return Err(Error::RoleNotFound);
        }
        Ok(())
    }
}

impl ClusterEdit<'_> {
    /// Protect explicit dependency targets before the caller takes the
    /// ACL catalog lock. Keep validation of missing names at the DDL
    /// site so object and permission errors retain their usual precedence.
    pub fn pin_role_references<'a>(&self, names: impl IntoIterator<Item = &'a str>) -> Result<(), Error> {
        let writer = self.shared();
        for name in names {
            if let Some(role) = writer.read.lookup::<Role>(Oid(2676), name.as_bytes())? {
                writer.pin_role(role.oid)?;
            }
        }
        Ok(())
    }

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
        if name.starts_with("pg_") {
            return Err(Error::ReservedRoleName(name.into()));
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
        if admins.is_empty() && members.is_empty() && parents.is_empty() {
            return Ok(());
        }
        w.initial_members(&role, &admins, &members, &parents)
    }

    pub fn rename_role(&self, actor: Oid, session: Oid, name: &str, dest: &str) -> Result<(), Error> {
        if dest.contains(['\n', '\r']) {
            return Err(Error::RoleNameNewline(dest.into()));
        }
        check_name(dest)?;
        let writer = self.shared();
        let before = writer.read.require::<Role>(writer.read.role_id(name)?)?;
        if before.oid == session {
            return Err(Error::CannotRenameActiveRole("session"));
        }
        if before.oid == actor {
            return Err(Error::CannotRenameActiveRole("current"));
        }
        for candidate in [name, dest] {
            if candidate.starts_with("pg_") || matches!(candidate, "public" | "none") {
                return Err(Error::ReservedRoleName(candidate.into()));
            }
        }
        if writer.read.lookup::<Role>(Oid(2676), dest.as_bytes())?.is_some() {
            return Err(Error::RoleExists(dest.into()));
        }
        if !writer.read.superuser(actor)? {
            return Err(Error::PermissionDenied("rename role"));
        }
        self.lock_role_row(before.oid)?;
        let after = Role { rolname: dest.into(), ..before.clone() };
        writer.change(Some(&before), Some(&after))
    }

    fn lock_role_row(&self, oid: Oid) -> Result<(), Error> {
        use catalog_storage::RowLockResult;
        let key = row_store::key(i64::from(oid));
        match self.tx.lock_row(Role::DEF.tablet(GLOBAL), &key, self.snapshot.version())? {
            RowLockResult::Locked => Ok(()),
            RowLockResult::Updated => Err(Error::TupleUpdated),
            RowLockResult::Deleted => Err(Error::TupleDeleted),
        }
    }

    pub fn alter_role(&self, actor: Oid, name: &str, options: RoleOptions) -> Result<(), Error> {
        let w = self.shared();
        let before = w.read.require::<Role>(w.read.role_id(name)?)?;
        if before.oid < Oid(FIRST) || !w.read.superuser(actor)? {
            return Err(Error::PermissionDenied("alter role"));
        }
        self.lock_role_row(before.oid)?;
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
        names: &[Option<&'a str>],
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
        let mut ids = Vec::new();
        // First pass: bind each name only when we reach it. A preceding lock
        // wait can invalidate later names, but never changes an already bound OID.
        for target in names {
            let name = target.ok_or(Error::SpecialDropRole)?;
            let snapshot = self.tx.view()?;
            let read = self.catalog.shared(snapshot.as_ref());
            let Some(role) = read.lookup::<Role>(Oid(2676), name.as_bytes())? else {
                if !if_exists {
                    return Err(Error::MissingMember("role", name.into()));
                }
                missing.push(name);
                continue;
            };
            if role.oid == actor {
                return Err(Error::CannotDropActiveRole("current"));
            }
            if role.oid == session {
                return Err(Error::CannotDropActiveRole("session"));
            }
            if role.oid == SUPERUSER {
                return Err(Error::PermissionDenied("drop current user"));
            }
            if role.oid < Oid(FIRST) {
                return Err(Error::PinnedRole(name.into()));
            }
            if ids.contains(&role.oid) {
                continue;
            }
            w.lock_role_object(role.oid, catalog_storage::ObjectLockMode::AccessExclusive)?;
            // Each pg_auth_members index scan starts with a fresh catalog
            // view. A wait deleting a child can outlive a concurrent revoke
            // of this role's own membership in a different parent.
            for index in [Oid(2694), Oid(2695)] {
                let snapshot = self.tx.view()?;
                let current = self.catalog.edit(self.tx, snapshot.as_ref());
                let writer = current.shared();
                for row in writer.read.children::<Membership>(index, role.oid)? {
                    writer.remove_membership(&row)?;
                }
            }
            ids.push(role.oid);
        }

        // Second pass: an earlier tuple delete can wait while a later role
        // is renamed. Fetch its current tuple by OID immediately before use.
        for id in ids {
            let snapshot = self.tx.view()?;
            let current = self.catalog.edit(self.tx, snapshot.as_ref());
            let w = current.shared();
            let read = w.read;
            let role = read.get::<Role>(id)?.ok_or(Error::TupleDeleted)?;
            let deps = read.all::<SharedDependency>()?;
            let mut details = Vec::new();
            let mut remote = std::collections::BTreeMap::<Oid, usize>::new();
            for edge in deps
                .iter()
                .filter(|d| d.refclassid == Role::DEF.oid && d.refobjid == role.oid)
            {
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
            current.lock_role_row(id)?;
            w.remove(&role)?;
            for row in read.all::<DbRoleSetting>()? {
                if row.setrole == id {
                    w.remove(&row)?;
                }
            }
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
        if edge.classid == Database::DEF.oid {
            return Ok(format!(
                "privileges for database {}",
                self.require::<Database>(edge.objid)?.datname
            ));
        }
        let db = self.require::<Database>(edge.dbid)?;
        let local = self.database(&db.datname)?;
        let object = if edge.classid == DefaultAcl::DEF.oid {
            let acl = local.require::<DefaultAcl>(edge.objid)?;
            let kind = acl.kind()?.plural();
            let owner = local.require::<Role>(acl.defaclrole)?;
            let mut label = format!(
                "default privileges on new {kind} belonging to role {}",
                owner.rolname
            );
            if acl.defaclnamespace != Oid::INVALID {
                let ns = local.require::<Namespace>(acl.defaclnamespace)?;
                label.push_str(&format!(" in schema {}", ns.nspname));
            }
            label
        } else if edge.classid == Namespace::DEF.oid {
            format!("schema {}", local.require::<Namespace>(edge.objid)?.nspname)
        } else if edge.classid == Proc::DEF.oid {
            let name = local
                .resolver()
                .with_search_path(path)
                .object_name(Oid::REGPROCEDURE, edge.objid)?;
            format!("function {name}")
        } else if edge.classid == TypeDefinition::DEF.oid {
            let name = local
                .resolver()
                .with_search_path(path)
                .format_type(edge.objid, None)?;
            format!("type {name}")
        } else if edge.classid == Statistics::DEF.oid {
            format!("statistics object {}", local.require::<Statistics>(edge.objid)?.stxname)
        } else if edge.classid == Publication::DEF.oid {
            format!(
                "publication {}",
                local.require::<Publication>(edge.objid)?.pubname
            )
        } else {
            let class = local.require::<Class>(edge.objid)?;
            let kind = match class.relkind.as_str() {
                "S" => "sequence",
                "v" => "view",
                "c" => "type",
                _ => "table",
            };
            let column = if edge.objsubid == 0 {
                String::new()
            } else {
                let attr = local.require::<Attribute>(Attribute::key_for(class.oid, edge.objsubid.try_into()?))?;
                format!("column {} of ", attr.attname)
            };
            format!(
                "{column}{kind} {}",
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
            "c" => "type",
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
        let sequences = self.lock_owned_sequences(std::iter::once(before.oid))?;
        w.transfer_relation(before, owner)?;
        for sequence in sequences {
            w.transfer_relation(sequence, owner)?;
        }
        Ok(())
    }
}

impl Writer<'_> {
    pub(super) fn transfer_type(self, id: Oid, owner: Oid) -> Result<(), Error> {
        let row = self.read.require::<TypeDefinition>(id)?;
        if row.typtype == "r" {
            let multi = self.read.require::<RangeDefinition>(id)?.rngmultitypid;
            self.transfer_type_pair(self.read.require::<TypeDefinition>(multi)?, owner)?;
        }
        self.transfer_type_pair(row, owner)
    }

    fn transfer_type_pair(self, row: TypeDefinition, owner: Oid) -> Result<(), Error> {
        let array = self.read.require::<TypeDefinition>(row.typarray)?;
        for old in [row, array] {
            let mut next = TypeDefinition {
                typowner: owner,
                ..old.clone()
            };
            self.transfer_acl(&old, &mut next)?;
            self.change_owned(Some(&old), Some(&next))?;
        }
        Ok(())
    }

    pub(super) fn transfer_relation(self, before: Class, owner: Oid) -> Result<(), Error> {
        for entry in self.read.children::<IndexEntry>(Oid(2678), before.oid)? {
            let old = self.read.require::<Class>(entry.indexrelid)?;
            let new = Class {
                relowner: owner,
                ..old.clone()
            };
            self.change(Some(&old), Some(&new))?;
        }
        let mut after = Class {
            relowner: owner,
            ..before.clone()
        };
        if after.reltype != Oid::INVALID {
            self.transfer_type(after.reltype, owner)?;
        }
        self.transfer_column_grants(&before, owner)?;
        self.transfer_acl(&before, &mut after)?;
        self.sync_toast_owner(&after)?;
        self.change_owned(Some(&before), Some(&after))
    }
}
