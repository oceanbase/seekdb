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

//! PostgreSQL data control language: role attributes, role membership and
//! object privileges, authorized against the catalog before they are staged.

use super::environment::Identity;
use super::{PointReads, Session};
use crate::dcl::{DclStatement, Grantee, PrivilegeChange, PrivilegeObject, RoleMembership};
use crate::rows::table_name;
use crate::{TableReference, TransactionCommand};
use catalog::{CatalogEdit, ClusterEdit, RoleAttributes, RoleSet};
use catalog_storage::Edit;
use catalog_storage::View;
use catalog_types::acl::{
    AclDropBehavior, AclItem, AclMode, AclModeChg, ACL_CREATE, ACL_ID_PUBLIC,
};
use error::transaction::Failure as TxFailure;
use parser::pg_dcl::RoleActivationSyntax;
use sql_error::{Diagnostic, SqlState};
use std::sync::Arc;

/// The grant options of `mode`, which live in the high half of `AclItem::rights`.
const fn grant_option(mode: AclMode) -> AclMode {
    mode << 32
}

fn denied(message: impl Into<String>) -> error::Error {
    Diagnostic::error(SqlState::INSUFFICIENT_PRIVILEGE, message).into()
}

fn denied_for(kind: &str, name: &str) -> error::Error {
    denied(format!("permission denied for {kind} \"{name}\""))
}

fn invalid_grant(message: impl Into<String>) -> error::Error {
    Diagnostic::error(SqlState::INVALID_GRANT_OPERATION, message).into()
}

fn require(allowed: bool, message: impl Into<String>) -> error::Result<()> {
    match allowed {
        true => Ok(()),
        false => Err(denied(message)),
    }
}

/// One object a privilege change applies to, with the owner PostgreSQL
/// records as grantor when a superuser acts.
#[derive(Clone, Copy)]
enum Object<'a> {
    Table {
        name: catalog::TableName<'a>,
        oid: catalog::Oid,
        owner: catalog::Oid,
    },
    Schema {
        name: &'a str,
        oid: catalog::Oid,
        owner: catalog::Oid,
    },
    Database {
        name: &'a str,
        oid: catalog::Oid,
        owner: catalog::Oid,
    },
}

impl Object<'_> {
    fn oid(&self) -> catalog::Oid {
        match self {
            Self::Table { oid, .. } | Self::Schema { oid, .. } | Self::Database { oid, .. } => *oid,
        }
    }

    fn owner(&self) -> catalog::Oid {
        match self {
            Self::Table { owner, .. }
            | Self::Schema { owner, .. }
            | Self::Database { owner, .. } => *owner,
        }
    }
}

/// The catalog state one DCL statement reads and writes.
struct Dcl<'a> {
    changes: &'a engine::CatalogTransaction<'a>,
    view: &'a dyn View,
    database: catalog::DatabaseCatalog<'a>,
    path: catalog::SearchPath<'a>,
    /// The roles the current role can exercise.
    roles: RoleSet,
    /// The attributes of the current role.
    me: RoleAttributes,
    current: catalog::Oid,
    session_user: catalog::Oid,
}

impl Dcl<'_> {
    fn cluster(&self) -> ClusterEdit<'_> {
        catalog::ClusterCatalog.edit(self.changes, self.view)
    }

    fn local(&self) -> CatalogEdit<'_> {
        self.database.edit(self.changes, self.view)
    }

    fn role(&self, name: &str) -> error::Result<RoleAttributes> {
        Ok(catalog::require_role(self.view, name)?)
    }

    fn grantees(&self, grantees: &[Grantee<'_>]) -> error::Result<Vec<catalog::Oid>> {
        grantees
            .iter()
            .map(|grantee| {
                Ok(match grantee {
                    Grantee::Public => ACL_ID_PUBLIC,
                    Grantee::Role(name) => self.role(name)?.oid,
                })
            })
            .collect()
    }

    fn resolve_table<'s, 'a>(&'s self, table: TableReference<'a>) -> error::Result<Object<'a>>
    where
        's: 'a,
    {
        let name = table_name(table)?;
        let relation = self
            .database
            .resolver(self.view)
            .with_search_path(self.path)
            .relation(name)?
            .ok_or(catalog::Error::TableNotFound)?;
        if !matches!(relation.relkind(), "r" | "v") {
            return Err(catalog::Error::WrongObjectType.into());
        }
        Ok(Object::Table {
            // The resolved name carries the schema the search path chose.
            name: relation.name(),
            oid: relation.oid(),
            owner: relation.owner(),
        })
    }

    fn resolve_schema<'a>(&self, name: &'a str) -> error::Result<Object<'a>> {
        let oid = self.database.schema_oid(self.view, name)?;
        Ok(Object::Schema {
            name,
            oid,
            owner: self.database.schema_owner(self.view, oid)?,
        })
    }

    fn resolve_database<'a>(&self, name: &'a str) -> error::Result<Object<'a>> {
        Ok(Object::Database {
            name,
            oid: catalog::ClusterCatalog.database_oid(self.view, name)?,
            owner: catalog::ClusterCatalog.database_owner(self.view, name)?,
        })
    }

    /// The privileges `roles` hold on `object`, grant options included.
    fn held(&self, object: &Object<'_>, mask: AclMode) -> error::Result<AclMode> {
        Ok(match object {
            Object::Table { oid, .. } => {
                catalog::pg_class_aclmask(&self.database, self.view, *oid, &self.roles, mask)?
            }
            Object::Schema { oid, .. } => {
                catalog::pg_namespace_aclmask(&self.database, self.view, *oid, &self.roles, mask)?
            }
            Object::Database { oid, .. } => catalog::pg_database_aclmask(
                &catalog::ClusterCatalog,
                self.view,
                *oid,
                &self.roles,
                mask,
            )?,
        })
    }

    fn create_role(
        &self,
        name: &str,
        options: catalog::RoleOptions,
    ) -> error::Result<&'static str> {
        let superuser = self.me.superuser;
        require(
            superuser || self.me.create_role,
            "permission denied to create role",
        )?;
        if options.superuser == Some(true) {
            require(superuser, "must be superuser to create superusers")?;
        }
        if options.replication == Some(true) {
            require(superuser, "must be superuser to create replication roles")?;
        }
        if options.bypass_rls == Some(true) {
            require(superuser, "must be superuser to create bypass RLS roles")?;
        }
        if options.create_db == Some(true) {
            require(
                superuser || self.me.create_db,
                "must have CREATEDB privilege to create a CREATEDB role",
            )?;
        }
        self.cluster().create_role(name, self.current, options)?;
        Ok("CREATE ROLE")
    }

    /// Refuse the role changes the current role is not allowed to make.
    fn check_role_options(
        &self,
        target: &RoleAttributes,
        options: &catalog::RoleOptions,
        rename: bool,
    ) -> error::Result<()> {
        let superuser = self.me.superuser;
        let createrole = self.me.create_role;
        if superuser {
            return Ok(());
        }
        if target.oid != self.current {
            require(createrole, "permission denied to alter role")?;
            require(!target.superuser, "must be superuser to alter superusers")?;
        }
        if options.superuser.is_some() {
            require(superuser, "must be superuser to change superuser status")?;
        }
        if options.replication.is_some() {
            require(superuser, "must be superuser to change replication status")?;
        }
        if options.bypass_rls.is_some() {
            require(superuser, "must be superuser to change bypass RLS status")?;
        }
        if options.valid_until.is_some() {
            require(superuser, "must be superuser to set valid until")?;
        }
        if options.create_role.is_some() {
            require(
                createrole,
                "must have CREATEROLE privilege to change createrole status",
            )?;
        }
        if options.create_db.is_some() {
            require(
                self.me.create_db,
                "must have CREATEDB privilege to change createdb status",
            )?;
        }
        if options.inherit.is_some() {
            require(
                createrole,
                "must have CREATEROLE privilege to change inherit status",
            )?;
        }
        if options.login.is_some() {
            require(
                createrole,
                "must have CREATEROLE privilege to change login status",
            )?;
        }
        if options.connlimit.is_some() {
            require(
                createrole,
                "must have CREATEROLE privilege to change connection limit",
            )?;
        }
        if rename {
            require(
                createrole && self.roles.is_admin_of(target.oid),
                format!("must have admin option on role \"{}\"", target.name),
            )?;
        }
        Ok(())
    }

    fn alter_role(
        &self,
        name: &str,
        rename: Option<&str>,
        options: catalog::RoleOptions,
    ) -> error::Result<&'static str> {
        let target = self.role(name)?;
        self.check_role_options(&target, &options, rename.is_some())?;
        let attributes = options.superuser.is_some()
            || options.inherit.is_some()
            || options.create_role.is_some()
            || options.create_db.is_some()
            || options.login.is_some()
            || options.replication.is_some()
            || options.bypass_rls.is_some()
            || options.connlimit.is_some()
            || options.password.is_some()
            || options.valid_until.is_some()
            || options.config.is_some();
        if !attributes && rename.is_none() {
            return Err(Diagnostic::error(
                SqlState::SYNTAX_ERROR,
                "ALTER ROLE requires at least one option",
            )
            .into());
        }
        if attributes {
            self.cluster().alter_role(name, options)?;
        }
        if let Some(new_name) = rename {
            self.cluster().rename_role(name, new_name)?;
        }
        Ok("ALTER ROLE")
    }

    fn drop_role(&self, names: &[&str], if_exists: bool) -> error::Result<&'static str> {
        for name in names {
            let Some(target) = catalog::ClusterCatalog.role(self.view, name)? else {
                if if_exists {
                    continue;
                }
                return Err(catalog::Error::UndefinedRole.into());
            };
            require(
                self.me.superuser || self.me.create_role,
                "permission denied to drop role",
            )?;
            require(
                self.me.superuser || !target.superuser,
                "must be superuser to drop superusers",
            )?;
            if target.oid == self.current || target.oid == self.session_user {
                return Err(invalid_grant("current user cannot be dropped"));
            }
            let result = self
                .local()
                .require_unowned_role(target.oid)
                .and_then(|()| self.cluster().drop_role(name));
            result.map_err(|error| match error {
                catalog::Error::DependentObjects => error::Error::from(Diagnostic::error(
                    SqlState::DEPENDENT_OBJECTS_STILL_EXIST,
                    format!("role \"{name}\" cannot be dropped because some objects depend on it"),
                )),
                error => error.into(),
            })?;
        }
        Ok("DROP ROLE")
    }

    fn membership(&self, membership: &RoleMembership<'_>) -> error::Result<&'static str> {
        let grantor = match membership.granted_by {
            Some(name) => {
                let grantor = self.role(name)?;
                require(
                    self.me.superuser
                        || grantor.oid == self.current
                        || self.roles.is_admin_of(grantor.oid),
                    format!("permission denied to grant role \"{name}\""),
                )?;
                grantor.oid
            }
            None => self.current,
        };
        let roles = membership
            .roles
            .iter()
            .map(|name| self.role(name))
            .collect::<error::Result<Vec<_>>>()?;
        let members = membership
            .members
            .iter()
            .map(|name| self.role(name))
            .collect::<error::Result<Vec<_>>>()?;
        for role in &roles {
            require(
                self.roles.superuser || self.roles.is_admin_of(role.oid),
                format!(
                    "permission denied to {} role \"{}\"",
                    if membership.grant { "grant" } else { "revoke" },
                    role.name
                ),
            )?;
        }
        let cluster = self.cluster();
        for role in &roles {
            for member in &members {
                if membership.grant {
                    cluster.grant_role(
                        role.oid,
                        member.oid,
                        grantor,
                        membership.admin_option,
                        true,
                        true,
                    )?;
                } else {
                    // Revoking a membership that was never granted is a
                    // warning in PostgreSQL, not an error.
                    let result = cluster.revoke_role(
                        role.oid,
                        member.oid,
                        grantor,
                        membership.admin_option,
                        membership.cascade,
                    );
                    match result {
                        Err(catalog::Error::UndefinedObject) => {}
                        other => other?,
                    }
                }
            }
        }
        Ok(if membership.grant {
            "GRANT ROLE"
        } else {
            "REVOKE ROLE"
        })
    }

    /// Apply one privilege change to one object for every grantee.
    fn change_object(
        &self,
        change: &PrivilegeChange<'_>,
        grantees: &[catalog::Oid],
        granted_by: Option<catalog::Oid>,
        object: &Object<'_>,
    ) -> error::Result<()> {
        let (kind, name) = match object {
            Object::Table { name, .. } => ("table", name.table),
            Object::Schema { name, .. } => ("schema", *name),
            Object::Database { name, .. } => ("database", *name),
        };
        // Every privilege is checked for its grant option, as PostgreSQL
        // does for grants and revokes alike. A column falls back to the
        // table while it has no ACL of its own.
        for privilege in &change.privileges {
            let option = grant_option(privilege.mode);
            if privilege.columns.is_empty() {
                if self.held(object, option)? & option != option {
                    return Err(denied_for(kind, name));
                }
                continue;
            }
            for column in &privilege.columns {
                let have = catalog::pg_attribute_aclmask(
                    &self.database,
                    self.view,
                    object.oid(),
                    self.database
                        .column_attnum(self.view, object.oid(), column)?,
                    &self.roles,
                    option,
                )?;
                let covered = if have == 0 {
                    self.held(object, option)? & option == option
                } else {
                    have & option == option
                };
                if !covered {
                    return Err(denied_for(kind, name));
                }
            }
        }
        // A superuser grants and revokes as the owner of the object.
        let grantor = match granted_by {
            Some(grantor) => grantor,
            None if self.roles.superuser => object.owner(),
            None => self.current,
        };
        let behavior = if change.cascade {
            AclDropBehavior::Cascade
        } else {
            AclDropBehavior::Restrict
        };
        let (cluster, local) = (self.cluster(), self.local());
        for grantee in grantees {
            for privilege in &change.privileges {
                // A plain revoke takes the grant option with the privilege;
                // `GRANT OPTION FOR` takes only the option.
                let item = match (change.grant, change.grant_option) {
                    (true, true) => AclItem::new(*grantee, grantor, privilege.mode, privilege.mode),
                    (true, false) => AclItem::new(*grantee, grantor, privilege.mode, 0),
                    (false, true) => AclItem::new(*grantee, grantor, 0, privilege.mode),
                    (false, false) => {
                        AclItem::new(*grantee, grantor, privilege.mode, privilege.mode)
                    }
                };
                match object {
                    Object::Table { name, .. } if privilege.columns.is_empty() => {
                        if change.grant {
                            local.grant_table(*name, item)?
                        } else {
                            local.revoke_table(*name, item, behavior)?
                        }
                    }
                    Object::Table { name, .. } => {
                        for column in &privilege.columns {
                            if change.grant {
                                local.grant_column(*name, column, item)?
                            } else {
                                local.revoke_column(*name, column, item, behavior)?
                            }
                        }
                    }
                    Object::Schema { name, .. } => {
                        if change.grant {
                            local.grant_schema(name, item)?
                        } else {
                            local.revoke_schema(name, item, behavior)?
                        }
                    }
                    Object::Database { name, .. } => {
                        if change.grant {
                            cluster.grant_database(name, item)?
                        } else {
                            cluster.revoke_database(name, item, behavior)?
                        }
                    }
                }
            }
        }
        Ok(())
    }

    fn privileges(&self, change: &PrivilegeChange<'_>) -> error::Result<&'static str> {
        let grantees = self.grantees(&change.grantees)?;
        let granted_by = match change.granted_by {
            Some(name) => {
                let grantor = self.role(name)?;
                require(
                    self.roles.superuser || self.roles.has_privs_of(grantor.oid),
                    format!("permission denied for role \"{name}\""),
                )?;
                Some(grantor.oid)
            }
            None => None,
        };
        match &change.object {
            PrivilegeObject::Tables(tables) => {
                for table in tables {
                    let object = self.resolve_table(*table)?;
                    self.change_object(change, &grantees, granted_by, &object)?;
                }
            }
            PrivilegeObject::Schemas(schemas) => {
                for schema in schemas {
                    let object = self.resolve_schema(schema)?;
                    self.change_object(change, &grantees, granted_by, &object)?;
                }
            }
            PrivilegeObject::Databases(databases) => {
                for database in databases {
                    let object = self.resolve_database(database)?;
                    self.change_object(change, &grantees, granted_by, &object)?;
                }
            }
            PrivilegeObject::AllTablesInSchemas(schemas) => {
                if change
                    .privileges
                    .iter()
                    .any(|privilege| !privilege.columns.is_empty())
                {
                    return Err(invalid_grant(
                        "cannot specify column names when granting on all tables in schema",
                    ));
                }
                for schema in schemas {
                    for table in self.database.schema_tables(self.view, schema)? {
                        let object = Object::Table {
                            name: catalog::TableName {
                                schema,
                                table: &table.name,
                            },
                            oid: table.oid,
                            owner: table.owner,
                        };
                        self.change_object(change, &grantees, granted_by, &object)?;
                    }
                }
            }
            PrivilegeObject::DefaultTables | PrivilegeObject::DefaultSchemas => {
                unreachable!("default privileges take another path")
            }
        }
        Ok(if change.grant { "GRANT" } else { "REVOKE" })
    }

    fn default_privileges(
        &self,
        role: Option<&str>,
        schemas: &[&str],
        change: &PrivilegeChange<'_>,
    ) -> error::Result<&'static str> {
        let role = match role {
            Some(name) => self.role(name)?,
            None => catalog::ClusterCatalog
                .role_by_oid(self.view, self.current)?
                .ok_or(catalog::Error::UndefinedRole)?,
        };
        require(
            self.roles.superuser || self.roles.has_privs_of(role.oid),
            "permission denied to change default privileges",
        )?;
        let objtype = match change.object {
            PrivilegeObject::DefaultTables => 'r',
            PrivilegeObject::DefaultSchemas => 'n',
            _ => unreachable!("default privilege object"),
        };
        if !schemas.is_empty() && objtype == 'n' {
            return Err(invalid_grant("cannot specify SCHEMA when using ON SCHEMAS"));
        }
        if change
            .privileges
            .iter()
            .any(|privilege| !privilege.columns.is_empty())
        {
            return Err(invalid_grant(
                "cannot specify column names in ALTER DEFAULT PRIVILEGES",
            ));
        }
        let mut namespaces = Vec::with_capacity(schemas.len());
        for schema in schemas {
            let oid = self.database.schema_oid(self.view, schema)?;
            let have = catalog::pg_namespace_aclmask(
                &self.database,
                self.view,
                oid,
                &self.roles,
                ACL_CREATE,
            )?;
            if have & ACL_CREATE != ACL_CREATE {
                return Err(denied_for("schema", schema));
            }
            namespaces.push(oid);
        }
        if namespaces.is_empty() {
            namespaces.push(catalog::Oid(0));
        }
        let grantees = self.grantees(&change.grantees)?;
        let local = self.local();
        for namespace in namespaces {
            for grantee in &grantees {
                for privilege in &change.privileges {
                    // The future owner is the grantor of every default entry.
                    let item = match (change.grant, change.grant_option) {
                        (true, true) => {
                            AclItem::new(*grantee, role.oid, privilege.mode, privilege.mode)
                        }
                        (true, false) => AclItem::new(*grantee, role.oid, privilege.mode, 0),
                        (false, true) => AclItem::new(*grantee, role.oid, 0, privilege.mode),
                        (false, false) => {
                            AclItem::new(*grantee, role.oid, privilege.mode, privilege.mode)
                        }
                    };
                    local.set_default_acl(
                        role.oid,
                        namespace,
                        objtype,
                        item,
                        if change.grant {
                            AclModeChg::Add
                        } else {
                            AclModeChg::Del
                        },
                    )?;
                }
            }
        }
        Ok("ALTER DEFAULT PRIVILEGES")
    }
}

impl Session {
    /// Execute a DCL statement in the same transaction a DDL statement uses.
    pub(super) fn dcl(&mut self, command: DclStatement<'_>) -> error::Result<&'static str> {
        let implicit = self.active.is_none() && self.autocommit();
        if self.active.is_none() {
            self.active = Some(self.begin_transaction(false)?);
        }
        let result = self.stage_dcl(command);
        if implicit {
            self.transaction(if result.is_ok() {
                TransactionCommand::Commit
            } else {
                TransactionCommand::Rollback
            })?;
        }
        result
    }

    fn stage_dcl(&self, command: DclStatement<'_>) -> error::Result<&'static str> {
        let tx = self.active.as_ref().ok_or_else(sql_error::invalid_row)?;
        if tx.is_read_only() {
            return Err(TxFailure::ReadOnly.into());
        }
        let changes = self.instance.engine().catalog_transaction(tx);
        let view = changes.view()?;
        let environment = &self.instance.environment;
        let current = environment.role_identity().oid;
        let session_user = environment.user_identity().oid;
        let dcl = Dcl {
            changes: &changes,
            view: &*view,
            database: self.instance.catalog()?,
            path: environment.search_path(),
            roles: RoleSet::load(&*view, current)?,
            me: catalog::ClusterCatalog
                .role_by_oid(&*view, current)?
                .ok_or(catalog::Error::UndefinedRole)?,
            current,
            session_user,
        };
        match command {
            DclStatement::CreateRole { name, options } => dcl.create_role(name, options),
            DclStatement::AlterRole {
                name,
                rename,
                options,
            } => dcl.alter_role(name, rename, options),
            DclStatement::DropRole { names, if_exists } => dcl.drop_role(&names, if_exists),
            DclStatement::Membership(membership) => dcl.membership(&membership),
            DclStatement::Privileges(change) => dcl.privileges(&change),
            DclStatement::DefaultPrivileges {
                role,
                schemas,
                change,
            } => dcl.default_privileges(role, &schemas, &change),
        }
    }

    /// `SET ROLE`, `SET SESSION AUTHORIZATION`, and their `RESET` forms.
    pub(super) fn set_role(
        &mut self,
        activation: RoleActivationSyntax<'_>,
    ) -> error::Result<&'static str> {
        let tag = if activation.reset { "RESET" } else { "SET" };
        let snapshot = self.instance.engine().snapshot(self.active.as_ref())?;
        let transaction = self.active.is_some();
        let named = |name: &[u8]| -> error::Result<(RoleAttributes, Identity)> {
            let role = catalog::require_role(
                &snapshot,
                std::str::from_utf8(name).map_err(|_| sql_error::syntax())?,
            )?;
            let identity = Identity {
                oid: role.oid,
                name: Arc::from(role.name.as_str()),
            };
            Ok((role, identity))
        };
        // Decide the new identity before the session environment changes.
        let identity = if activation.session_authorization {
            let authenticated = catalog::ClusterCatalog
                .role_by_oid(&snapshot, self.authenticated.oid)?
                .ok_or(catalog::Error::UndefinedRole)?;
            require(
                authenticated.superuser,
                "permission denied to set session authorization",
            )?;
            Change::User(match activation.role {
                None => self.authenticated.clone(),
                Some(name) => {
                    let (role, identity) = named(name)?;
                    if !role.login {
                        return Err(Diagnostic::error(
                            SqlState::INVALID_AUTHORIZATION_SPECIFICATION,
                            format!("role \"{}\" is not permitted to log in", role.name),
                        )
                        .into());
                    }
                    identity
                }
            })
        } else {
            let role = match activation.role {
                None => None,
                Some(name) => {
                    let (attributes, role) = named(name)?;
                    let session = self.instance.environment.user_identity();
                    let roles = RoleSet::load(&snapshot, session.oid)?;
                    require(
                        roles.superuser
                            || attributes.oid == session.oid
                            || roles.can_set_role(attributes.oid),
                        format!("permission denied to set role \"{}\"", attributes.name),
                    )?;
                    Some(role)
                }
            };
            Change::Role {
                role,
                local: activation.local,
            }
        };
        match identity {
            Change::User(user) => self.instance.environment.set_user(user, transaction),
            Change::Role { role, local } => {
                self.instance.environment.set_role(role, local, transaction)
            }
        }
        // The `$user` schema and the role behind every later check changed.
        self.point_reads = PointReads::default();
        Ok(tag)
    }
}

/// How `SET ROLE` and `SET SESSION AUTHORIZATION` change the session.
enum Change {
    User(super::environment::Identity),
    Role {
        role: Option<super::environment::Identity>,
        local: bool,
    },
}
