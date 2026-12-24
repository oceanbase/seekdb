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
use super::membership::MembershipWrites;

pub(super) const SUPERUSER: Oid = Oid(10);

pub(super) enum MissingRolePrivilege {
    Superuser,
    CreateRole,
    Admin,
}

impl Role {
    pub(crate) fn new(oid: Oid, name: &str, options: RoleOptions) -> Self {
        Self {
            oid,
            rolname: name.into(),
            rolsuper: options.superuser.unwrap_or(false).into(),
            rolinherit: options.inherit.unwrap_or(true).into(),
            rolcreaterole: options.createrole.unwrap_or(false).into(),
            rolcreatedb: options.createdb.unwrap_or(false).into(),
            rolcanlogin: options.login.unwrap_or(false).into(),
            rolreplication: options.replication.unwrap_or(false).into(),
            rolbypassrls: options.bypassrls.unwrap_or(false).into(),
            rolconnlimit: options.connection_limit.unwrap_or(-1).into(),
            rolpassword: options.password.flatten(),
            rolvaliduntil: None,
        }
    }

    pub(crate) const DATABASE_OWNER: Oid = Oid(6171);
    pub(crate) const READ_ALL_DATA: Oid = Oid(6181);
    pub(crate) const WRITE_ALL_DATA: Oid = Oid(6182);
    pub(crate) const MAINTAIN: Oid = Oid(6337);
    pub(crate) const BUILTINS: &'static [(Oid, &'static str)] = &[
        (Oid(3373), "pg_monitor"),
        (Oid(3377), "pg_stat_scan_tables"),
        (Oid(4569), "pg_read_server_files"),
        (Oid(4570), "pg_write_server_files"),
        (Oid(4571), "pg_execute_server_program"),
        (Oid(3374), "pg_read_all_settings"),
        (Oid(3375), "pg_read_all_stats"),
        (Oid(4200), "pg_signal_backend"),
        (Self::DATABASE_OWNER, "pg_database_owner"),
        (Self::READ_ALL_DATA, "pg_read_all_data"),
        (Self::WRITE_ALL_DATA, "pg_write_all_data"),
        (Self::MAINTAIN, "pg_maintain"),
    ];
}

impl Reader<'_> {
    pub(super) fn check_role_creation(self, actor: Oid, name: &str) -> Result<(), Error> {
        if !self.superuser(actor)? && self.require::<Role>(actor)?.rolcreaterole == 0 {
            return Err(Error::PermissionDenied("create role"));
        }
        check_name(name)?;
        if self.lookup::<Role>(Oid(2676), name.as_bytes())?.is_some() {
            return Err(Error::RoleExists(name.into()));
        }
        Ok(())
    }

    pub(super) fn missing_role_privilege(self, actor: Oid, target: &Role) -> Result<Option<MissingRolePrivilege>, Error> {
        Ok(if self.superuser(actor)? {
            None
        } else if target.rolsuper != 0 {
            Some(MissingRolePrivilege::Superuser)
        } else if self.require::<Role>(actor)?.rolcreaterole == 0 {
            Some(MissingRolePrivilege::CreateRole)
        } else if !self.role_privilege(actor, target.oid, "MEMBER WITH ADMIN OPTION")? {
            Some(MissingRolePrivilege::Admin)
        } else {
            None
        })
    }

    fn check_role_admin(self, actor: Oid, target: &Role, verb: &str) -> Result<(), Error> {
        let detail = match self.missing_role_privilege(actor, target)? {
            None => return Ok(()),
            Some(MissingRolePrivilege::Superuser) =>
                format!("Only roles with the SUPERUSER attribute may {verb} roles with the SUPERUSER attribute."),
            Some(MissingRolePrivilege::CreateRole | MissingRolePrivilege::Admin) =>
                format!(r#"Only roles with the CREATEROLE attribute and the ADMIN option on role "{}" may {verb} this role."#, target.rolname),
        };
        Err(Error::RolePermission(format!("{verb} role"), detail))
    }

    fn check_role_attributes(self, actor: Oid, options: &RoleOptions, creating: bool) -> Result<(), Error> {
        if options.connection_limit.is_some_and(|limit| limit < -1) {
            return Err(Error::InvalidCatalog);
        }
        if self.superuser(actor)? { return Ok(()); }
        let user = self.require::<Role>(actor)?;
        for (name, setting, held) in [
            ("SUPERUSER", options.superuser, user.rolsuper),
            ("REPLICATION", options.replication, user.rolreplication),
            ("BYPASSRLS", options.bypassrls, user.rolbypassrls),
            ("CREATEDB", options.createdb, user.rolcreatedb),
        ] {
            if held == 0 && setting.is_some_and(|enabled| enabled || !creating) {
                let (action, operation) = if creating {
                    ("create role", "create roles with")
                } else {
                    ("alter role", "change")
                };
                return Err(Error::RolePermission(action.into(),
                    format!("Only roles with the {name} attribute may {operation} the {name} attribute.")));
            }
        }
        Ok(())
    }

    pub(crate) fn superuser(self, actor: Oid) -> Result<bool, Error> {
        Ok(actor == SUPERUSER
            || self
                .get::<Role>(actor)?
                .ok_or(Error::RoleNotFound)?
                .rolsuper
                != 0)
    }
}

#[derive(Default, Clone)]
pub struct RoleOptions {
    pub connection_limit: Option<i32>,
    pub login: Option<bool>,
    pub inherit: Option<bool>,
    pub superuser: Option<bool>,
    pub createrole: Option<bool>,
    pub createdb: Option<bool>,
    pub replication: Option<bool>,
    pub bypassrls: Option<bool>,
    /// None leaves the verifier unchanged, Some(None) clears it.
    pub password: Option<Option<String>>,
}

pub struct RoleDefinition<'a> {
    pub self_grant: MemberOptions,
    pub name: &'a str,
    pub options: RoleOptions,
    pub admins: Vec<&'a str>,
    pub members: Vec<&'a str>,
    pub parents: Vec<&'a str>,
}

pub(super) fn role_object(id: Oid) -> Result<catalog_storage::LockObject, Error> {
    Ok(catalog_storage::LockObject {
        kind: catalog_storage::ObjectLockKind::Role,
        id: GLOBAL.lock_key(id)?,
    })
}

impl ClusterEdit<'_> {
    pub(super) fn lock_role(&self, id: Oid, mode: catalog_storage::ObjectLockMode) -> Result<(), Error> {
        self.tx.lock(role_object(id)?, mode, false)?;
        Ok(())
    }

    pub fn create_role(&self, actor: Oid, definition: RoleDefinition<'_>) -> Result<(), Error> {
        let RoleDefinition {
            name,
            options,
            admins,
            self_grant,
            members,
            parents,
        } = definition;
        let w = self.shared();
        w.read.check_role_creation(actor, name)?;
        w.read.check_role_attributes(actor, &options, true)?;
        let role = Role::new(w.oid()?, name, options);
        w.insert(&role)?;
        w.initial_members(actor, self_grant, &role, &admins, &members, &parents)
    }

    pub fn rename_role(&self, actor: Oid, session: Oid, name: &str, dest: &str) -> Result<bool, Error> {
        use catalog_storage::RowLockResult;
        check_name(dest)?;
        let writer = self.shared();
        let before = writer.read.require::<Role>(writer.read.role_id(name)?)?;
        if before.oid == session || before.oid == actor || before.oid < Oid(FIRST)
            || dest.starts_with("pg_") || matches!(dest, "public" | "none")
        {
            return Err(Error::PermissionDenied("rename role"));
        }
        writer.read.check_role_admin(actor, &before, "rename")?;
        if writer.read.lookup::<Role>(Oid(2676), dest.as_bytes())?.is_some() {
            return Err(Error::RoleExists(dest.into()));
        }
        let key = row_store::key(i64::from(before.oid));
        match self.tx.lock_row(Role::DEF.tablet(GLOBAL), &key, self.snapshot.version())? {
            RowLockResult::Locked => {}
            RowLockResult::Updated => return Err(Error::TupleUpdated),
            RowLockResult::Deleted => return Err(Error::TupleDeleted),
        }
        let mut after = Role { rolname: dest.into(), ..before.clone() };
        let cleared = before.rolpassword.as_deref().is_some_and(|p| p.starts_with("md5"));
        if cleared { after.rolpassword = None; }
        writer.change(Some(&before), Some(&after))?;
        Ok(cleared)
    }

    pub fn alter_role(&self, actor: Oid, name: &str, options: RoleOptions) -> Result<(), Error> {
        let w = self.shared();
        let before = w.read.require::<Role>(w.read.role_id(name)?)?;
        let superuser = w.read.superuser(actor)?;
        if options.password.is_some() && !superuser {
            if before.rolsuper != 0 {
                return Err(Error::RolePermission("alter role".into(),
                    "Only roles with the SUPERUSER attribute may alter roles with the SUPERUSER attribute.".into()));
            }
            if actor != before.oid && (w.read.require::<Role>(actor)?.rolcreaterole == 0
                || !w.read.role_privilege(actor, before.oid, "MEMBER WITH ADMIN OPTION")?)
            {
                return Err(Error::RolePermission("alter role".into(),
                    "To change another role's password, the current user must have the CREATEROLE attribute and the ADMIN option on the role.".into()));
            }
        }
        let attributes = [options.login, options.inherit, options.superuser, options.createdb,
            options.createrole, options.replication, options.bypassrls];
        if before.oid < Oid(FIRST) {
            return Err(Error::PermissionDenied("alter role"));
        }
        if attributes.iter().any(Option::is_some) || options.connection_limit.is_some() {
            w.read.check_role_admin(actor, &before, "alter")?;
            w.read.check_role_attributes(actor, &options, false)?;
        }
        let mut after = before.clone();
        if let Some(verifier) = options.password {
            after.rolpassword = verifier;
        }
        if let Some(limit) = options.connection_limit {
            after.rolconnlimit = limit.into();
        }
        if let Some(value) = options.login {
            after.rolcanlogin = value.into();
        }
        if let Some(value) = options.inherit {
            after.rolinherit = value.into();
        }
        if let Some(value) = options.superuser {
            after.rolsuper = value.into();
        }
        if let Some(value) = options.createrole {
            after.rolcreaterole = value.into();
        }
        if let Some(value) = options.createdb {
            after.rolcreatedb = value.into();
        }
        if let Some(value) = options.replication {
            after.rolreplication = value.into();
        }
        if let Some(value) = options.bypassrls {
            after.rolbypassrls = value.into();
        }
        if before != after {
            // ALTER updates pg_authid, without excluding dependency publishers
            // that only take an AccessShare lock on the role OID.
            w.lock_catalog_row(Role::DEF.tablet(GLOBAL), before.oid)?;
            w.change(Some(&before), Some(&after))?;
        }
        Ok(())
    }
}

impl DatabaseCatalog<'_> {
    pub fn drop_roles<'a>(
        &self,
        tx: &impl catalog_storage::SchemaChange,
        actor: Oid,
        session: Oid,
        names: &[&'a str],
        if_exists: bool,
        path: crate::SearchPath<'_>,
    ) -> Result<Vec<&'a str>, Error> {
        let initial = tx.view()?;
        let read = ClusterCatalog.shared(initial.as_ref());
        if !read.superuser(actor)? && read.require::<Role>(actor)?.rolcreaterole == 0 {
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
            if role.oid == actor {
                return Err(Error::DropCurrentUser);
            }
            if role.oid == SUPERUSER || role.oid == session {
                return Err(Error::PermissionDenied("drop current user"));
            }
            read.check_role_admin(actor, &role, "drop")?;
            if role.oid < Oid(FIRST) {
                return Err(Error::PinnedRole(name.into()));
            }
            if dropping.insert(role.oid) {
                roles.push(role);
            }
        }
        if dropping.is_empty() {
            return Ok(missing);
        }
        self.lock_drop_targets(tx, || {
            let edit = ClusterCatalog.edit(tx, initial.as_ref());
            for &id in &dropping {
                edit.lock_role(id, catalog_storage::ObjectLockMode::AccessExclusive)?;
            }
            // Like DropRole, reject remaining dependencies before a tuple
            // delete can wait on ALTER ROLE. Recheck under the settings lock
            // below for writers still publishing through pin_roles.
            let current = tx.view()?;
            let selected = ClusterCatalog.edit(tx, current.as_ref());
            let writer = selected.shared();
            let removing = MembershipWrites::for_drop(writer.read, &dropping)?;
            writer.read.check_role_dependencies(&removing, &roles, self.database_oid(), path)?;
            let locked = removing.lock(writer)?;
            for &id in &dropping {
                match edit.shared().lock_catalog_row(Role::DEF.tablet(GLOBAL), id) {
                    Err(Error::TupleDeleted) => return Err(Error::ConcurrentRoleDrop(id)),
                    result => result?,
                }
            }
            // Stage both the membership and its grantor dependency in this
            // attempt. A settings-lock retry must roll back both.
            locked.apply(writer)
        }).map_err(|err| err.downcast::<Error>().unwrap_or_else(Error::from))?;
        let database = self.database_oid();
        let snapshot = tx.view()?;
        let edit = ClusterCatalog.edit(tx, snapshot.as_ref());
        let w = edit.shared();
        let read = w.read;
        for role in &mut roles {
            *role = read.get::<Role>(role.oid)?.ok_or(Error::ConcurrentRoleDrop(role.oid))?;
        }
        let remaining = MembershipWrites::for_drop(read, &dropping)?;
        read.check_role_dependencies(&remaining, &roles, database, path)?;
        if !remaining.is_empty() {
            // A concurrent CREATE ROLE may have added an initial membership.
            // Never wait for an unselected row under the settings lock.
            return Err(Error::TupleUpdated);
        }
        for row in read.all::<DbRoleSetting>()? {
            if dropping.contains(&row.setrole) {
                w.remove(&row)?;
            }
        }
        for role in &roles {
            w.set_role_comment(role.oid, None)?;
            w.remove(role)?;
        }
        Ok(missing)
    }
}

impl Reader<'_> {
    fn check_role_dependencies(
        self, removing: &MembershipWrites, roles: &[Role], database: Oid, path: crate::SearchPath<'_>,
    ) -> Result<(), Error> {
        // Ignore memberships that disappear with a role or member. A grantor
        // may disappear only if the same batch removes all of its grants.
        let deps = self.all::<SharedDependency>()?;
        for role in roles {
            let mut details = Vec::new();
            let mut remote = std::collections::BTreeMap::<Oid, usize>::new();
            for edge in deps
                .iter()
                .filter(|d| d.refclassid == Role::DEF.oid && d.refobjid == role.oid)
            {
                if edge.classid == Membership::DEF.oid && removing.contains(edge.objid) {
                    continue;
                }
                if edge.dbid != Oid::INVALID && edge.dbid != database {
                    *remote.entry(edge.dbid).or_default() += 1;
                } else {
                    details.push((edge.objid, self.describe_role_dependency(edge, path)?));
                }
            }
            for (id, count) in remote {
                let db = self.require::<Database>(id)?;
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
        Ok(())
    }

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
        if edge.classid == Tablespace::DEF.oid {
            let space = self.require::<Tablespace>(edge.objid)?;
            return Ok(format!("owner of tablespace {}", space.spcname));
        }
        if edge.classid == Database::DEF.oid {
            let database = self.require::<Database>(edge.objid)?;
            let kind = if edge.deptype == "o" { "owner of" } else { "privileges for" };
            return Ok(format!("{kind} database {}", database.datname));
        }
        let db = self.require::<Database>(edge.dbid)?;
        let local = self.database(&db.datname)?;
        if edge.classid == Policy::DEF.oid {
            let policy = local.require::<Policy>(edge.objid)?;
            let table = local.require::<Class>(policy.polrelid)?;
            return Ok(format!("target of policy {} on table {}", policy.polname, table.relname));
        }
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
        } else if edge.classid == Language::DEF.oid {
            format!("language {}", local.require::<Language>(edge.objid)?.lanname)
        } else if edge.classid == LargeObject::DEF.oid {
            format!("large object {}", edge.objid.0)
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
        } else if edge.classid == Operator::DEF.oid {
            local.resolver().with_search_path(path).operator_label(edge.objid)?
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
        self.reassign_relation(&before, owner)?;
        for sequence in sequences {
            self.reassign_relation(&sequence, owner)?;
        }
        Ok(())
    }
}

impl Writer<'_> {
    // As in shdepLockAndCheckObject, recheck the original OID after waiting,
    // never a replacement with the same name. The bootstrap owner is pinned.
    pub(crate) fn pin_owner(self, owner: Oid) -> Result<(), Error> {
        if owner != role::SUPERUSER {
            ClusterCatalog.edit(self.tx, self.read.snapshot)
                .lock_role(owner, catalog_storage::ObjectLockMode::AccessShare)?;
            let snapshot = self.tx.view()?;
            ClusterCatalog.shared(snapshot.as_ref()).get::<Role>(owner)?
                .ok_or(Error::ConcurrentRoleDrop(owner))?;
        }
        Ok(())
    }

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
