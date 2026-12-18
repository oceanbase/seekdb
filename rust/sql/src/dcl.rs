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

//! PostgreSQL data control language: statement shapes the session executes.

use catalog_types::acl::{
    AclMode, ObjectType, ACL_CONNECT, ACL_CREATE, ACL_CREATE_TEMP, ACL_DELETE, ACL_INSERT,
    ACL_REFERENCES, ACL_SELECT, ACL_TRIGGER, ACL_TRUNCATE, ACL_UPDATE, ACL_USAGE,
};
use parser::pg_dcl::{self, DclSyntax, Grantee as GranteeSyntax, PrivilegeObjectSyntax};
use sql_error::{Diagnostic, SqlState};

use crate::TableReference;

/// A grantee of a privilege.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Grantee<'sql> {
    Public,
    Role(&'sql str),
}

/// One privilege of a `GRANT`/`REVOKE`. `all` covers every privilege the
/// object kind has; `columns` restricts it to the listed columns.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Privilege<'sql> {
    pub all: bool,
    pub mode: AclMode,
    pub columns: Vec<&'sql str>,
}

pub(crate) enum PrivilegeObject<'sql> {
    Tables(Vec<TableReference<'sql>>),
    Schemas(Vec<&'sql str>),
    Databases(Vec<&'sql str>),
    AllTablesInSchemas(Vec<&'sql str>),
    DefaultTables,
    DefaultSchemas,
}

pub(crate) struct PrivilegeChange<'sql> {
    pub grant: bool,
    /// `WITH GRANT OPTION` on a grant, `GRANT OPTION FOR` on a revoke.
    pub grant_option: bool,
    pub cascade: bool,
    pub privileges: Vec<Privilege<'sql>>,
    pub object: PrivilegeObject<'sql>,
    pub grantees: Vec<Grantee<'sql>>,
    pub granted_by: Option<&'sql str>,
}

pub(crate) struct RoleMembership<'sql> {
    pub grant: bool,
    /// `WITH ADMIN OPTION` on a grant, `ADMIN OPTION FOR` on a revoke.
    pub admin_option: bool,
    pub cascade: bool,
    pub roles: Vec<&'sql str>,
    pub members: Vec<&'sql str>,
    pub granted_by: Option<&'sql str>,
}

pub(crate) enum DclStatement<'sql> {
    CreateRole {
        name: &'sql str,
        options: catalog::RoleOptions,
    },
    AlterRole {
        name: &'sql str,
        rename: Option<&'sql str>,
        options: catalog::RoleOptions,
    },
    DropRole {
        names: Vec<&'sql str>,
        if_exists: bool,
    },
    Membership(RoleMembership<'sql>),
    Privileges(PrivilegeChange<'sql>),
    DefaultPrivileges {
        role: Option<&'sql str>,
        schemas: Vec<&'sql str>,
        change: PrivilegeChange<'sql>,
    },
}

fn invalid_grant(message: impl Into<String>) -> error::Error {
    Diagnostic::error(SqlState::INVALID_GRANT_OPERATION, message).into()
}

fn text(bytes: &[u8]) -> error::Result<&str> {
    std::str::from_utf8(bytes).map_err(|_| sql_error::syntax())
}

fn texts<'a>(parts: &[&'a [u8]]) -> error::Result<Vec<&'a str>> {
    parts.iter().map(|part| text(part)).collect()
}

/// The mode of a privilege name, before the object kind is known.
fn privilege_mode(name: &[u8]) -> error::Result<AclMode> {
    Ok(match text(name)?.to_ascii_lowercase().as_str() {
        "select" => ACL_SELECT,
        "insert" => ACL_INSERT,
        "update" => ACL_UPDATE,
        "delete" => ACL_DELETE,
        "truncate" => ACL_TRUNCATE,
        "references" => ACL_REFERENCES,
        "trigger" => ACL_TRIGGER,
        "usage" => ACL_USAGE,
        "create" => ACL_CREATE,
        "connect" => ACL_CONNECT,
        "temporary" => ACL_CREATE_TEMP,
        other => {
            return Err(invalid_grant(format!(
                "unrecognized privilege type {other}"
            )))
        }
    })
}

/// The PostgreSQL object kind behind a privilege target, which decides
/// which privileges and `ALL` are legal for it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Table,
    Schema,
    Database,
    Column,
}

impl Kind {
    fn object_type(self) -> ObjectType {
        match self {
            Self::Table | Self::Column => ObjectType::Table,
            Self::Schema => ObjectType::Schema,
            Self::Database => ObjectType::Database,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Table => "table",
            Self::Column => "column",
            Self::Schema => "schema",
            Self::Database => "database",
        }
    }

    fn accepts(self, mode: AclMode) -> bool {
        self.object_type().all_rights() & mode == mode
    }
}

/// Resolve `ALL` and reject privileges the object kind does not have, the
/// way PostgreSQL reports them while analyzing the statement.
fn privileges<'a>(
    syntax: &[pg_dcl::PrivilegeSyntax<'a>],
    kind: Kind,
) -> error::Result<Vec<Privilege<'a>>> {
    syntax
        .iter()
        .map(|privilege| {
            let all = privilege.name.eq_ignore_ascii_case(b"all");
            let target = match (kind, privilege.columns.is_empty()) {
                (Kind::Table, false) => Kind::Column,
                _ => kind,
            };
            if target == Kind::Column && matches!(kind, Kind::Schema | Kind::Database) {
                return Err(invalid_grant(format!(
                    "invalid privilege type {} for {}",
                    text(privilege.name)?,
                    kind.label()
                )));
            }
            let mode = if all {
                target.object_type().all_rights()
            } else {
                let mode = privilege_mode(privilege.name)?;
                if !target.accepts(mode) {
                    return Err(invalid_grant(format!(
                        "invalid privilege type {} for {}",
                        text(privilege.name)?,
                        target.label()
                    )));
                }
                mode
            };
            Ok(Privilege {
                all,
                mode,
                columns: texts(&privilege.columns)?,
            })
        })
        .collect()
}

fn grantees<'a>(syntax: &[GranteeSyntax<'a>]) -> error::Result<Vec<Grantee<'a>>> {
    syntax
        .iter()
        .map(|grantee| match grantee {
            GranteeSyntax::Public => Ok(Grantee::Public),
            GranteeSyntax::Role(name) => Ok(Grantee::Role(text(name)?)),
        })
        .collect()
}

fn privilege_change(
    syntax: pg_dcl::PrivilegeChangeSyntax<'_>,
    kind: Kind,
) -> error::Result<PrivilegeChange<'_>> {
    let object = match syntax.object {
        PrivilegeObjectSyntax::Tables(tables) => PrivilegeObject::Tables(
            tables
                .iter()
                .map(|table| {
                    Ok(TableReference {
                        schema: table.schema.map(|schema| schema.as_text()),
                        name: table.table.as_text(),
                    })
                })
                .collect::<error::Result<_>>()?,
        ),
        PrivilegeObjectSyntax::Schemas(names) => PrivilegeObject::Schemas(texts(&names)?),
        PrivilegeObjectSyntax::Databases(names) => PrivilegeObject::Databases(texts(&names)?),
        PrivilegeObjectSyntax::AllTablesInSchemas(names) => {
            PrivilegeObject::AllTablesInSchemas(texts(&names)?)
        }
        PrivilegeObjectSyntax::DefaultTables => PrivilegeObject::DefaultTables,
        PrivilegeObjectSyntax::DefaultSchemas => PrivilegeObject::DefaultSchemas,
    };
    let (grant, grant_option, cascade) = match syntax.mutation {
        pg_dcl::PrivilegeMutation::Grant { with_grant_option } => (true, with_grant_option, false),
        pg_dcl::PrivilegeMutation::Revoke {
            grant_option_for,
            cascade,
        } => (false, grant_option_for, cascade),
    };
    Ok(PrivilegeChange {
        grant,
        grant_option,
        cascade,
        privileges: privileges(&syntax.privileges, kind)?,
        object,
        grantees: grantees(&syntax.grantees)?,
        granted_by: syntax.granted_by.map(text).transpose()?,
    })
}

fn role_options(options: pg_dcl::RoleOptionsSyntax<'_>) -> error::Result<catalog::RoleOptions> {
    let password = match options.password {
        None => None,
        Some(None) => Some(None),
        Some(Some(plaintext)) => Some(Some(catalog::scram::encode(text(plaintext)?)?)),
    };
    Ok(catalog::RoleOptions {
        superuser: options.superuser,
        inherit: options.inherit,
        create_role: options.create_role,
        create_db: options.create_db,
        login: options.login,
        replication: options.replication,
        bypass_rls: options.bypass_rls,
        connlimit: options.connlimit,
        password,
        valid_until: options
            .valid_until
            .map(text)
            .transpose()?
            .map(str::to_owned),
        config: None,
        in_roles: texts(&options.in_roles)?
            .into_iter()
            .map(str::to_owned)
            .collect(),
        roles: texts(&options.roles)?
            .into_iter()
            .map(str::to_owned)
            .collect(),
        admin_roles: texts(&options.admin_roles)?
            .into_iter()
            .map(str::to_owned)
            .collect(),
    })
}

/// Resolve the DCL shape of a parsed PostgreSQL statement. `Ok(None)` means
/// the node is not a DCL statement.
pub(crate) fn prepare_dcl<'a>(node: &'a parser::Node) -> error::Result<Option<DclStatement<'a>>> {
    let syntax = match node
        .pg_dcl()
        .map_err(|message| Diagnostic::error(SqlState::SYNTAX_ERROR, message))?
    {
        Some(syntax) => syntax,
        None => return Ok(None),
    };
    let statement = match syntax {
        DclSyntax::CreateRole(create) => {
            let mut options = role_options(create.options)?;
            if create.login {
                options.login = Some(true);
            }
            DclStatement::CreateRole {
                name: text(create.name)?,
                options,
            }
        }
        DclSyntax::AlterRole(alter) => {
            let membership = !alter.options.in_roles.is_empty()
                || !alter.options.roles.is_empty()
                || !alter.options.admin_roles.is_empty();
            if membership {
                return Err(Diagnostic::error(
                    SqlState::SYNTAX_ERROR,
                    "membership options are only valid in CREATE ROLE",
                )
                .into());
            }
            DclStatement::AlterRole {
                name: text(alter.name)?,
                rename: alter.rename.map(text).transpose()?,
                options: role_options(alter.options)?,
            }
        }
        DclSyntax::DropRole(drop) => DclStatement::DropRole {
            names: texts(&drop.names)?,
            if_exists: drop.if_exists,
        },
        DclSyntax::Membership(membership) => {
            let (grant, admin_option, cascade) = match membership.mutation {
                pg_dcl::RoleMutation::Grant { with_admin_option } => {
                    (true, with_admin_option, false)
                }
                pg_dcl::RoleMutation::Revoke {
                    admin_option_for,
                    cascade,
                } => (false, admin_option_for, cascade),
            };
            DclStatement::Membership(RoleMembership {
                grant,
                admin_option,
                cascade,
                roles: texts(&membership.roles)?,
                members: texts(&membership.members)?,
                granted_by: membership.granted_by.map(text).transpose()?,
            })
        }
        DclSyntax::Privileges(change) => {
            let kind = match &change.object {
                PrivilegeObjectSyntax::Tables(_)
                | PrivilegeObjectSyntax::AllTablesInSchemas(_)
                | PrivilegeObjectSyntax::DefaultTables => Kind::Table,
                PrivilegeObjectSyntax::Schemas(_) | PrivilegeObjectSyntax::DefaultSchemas => {
                    Kind::Schema
                }
                PrivilegeObjectSyntax::Databases(_) => Kind::Database,
            };
            DclStatement::Privileges(privilege_change(change, kind)?)
        }
        DclSyntax::DefaultPrivileges(default) => {
            let kind = match default.change.object {
                PrivilegeObjectSyntax::DefaultTables => Kind::Table,
                PrivilegeObjectSyntax::DefaultSchemas => Kind::Schema,
                _ => unreachable!("default privilege object"),
            };
            DclStatement::DefaultPrivileges {
                role: default.role.map(text).transpose()?,
                schemas: texts(&default.schemas)?,
                change: privilege_change(default.change, kind)?,
            }
        }
    };
    Ok(Some(statement))
}
