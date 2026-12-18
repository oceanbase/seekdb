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

//! PostgreSQL data control language: the shapes a session executes.
//!
//! The grammar emits `Pg*` nodes for these statements; this module reads
//! them into borrowed syntax. Names keep their source bytes so the session
//! can report positions and resolve them against the catalog.

use crate::ast::LiteralKind;
use crate::node::{Kind, Node};
use crate::TableNameSyntax;

/// A grantee of a privilege: a role or `PUBLIC`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Grantee<'a> {
    Public,
    Role(&'a [u8]),
}

/// The options of `CREATE ROLE` and `ALTER ROLE`. `None` leaves the
/// attribute unchanged (or at its default for a new role).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RoleOptionsSyntax<'a> {
    pub superuser: Option<bool>,
    pub create_db: Option<bool>,
    pub create_role: Option<bool>,
    pub inherit: Option<bool>,
    pub login: Option<bool>,
    pub replication: Option<bool>,
    pub bypass_rls: Option<bool>,
    pub connlimit: Option<i64>,
    /// `Some(None)` is `PASSWORD NULL`.
    pub password: Option<Option<&'a [u8]>>,
    pub valid_until: Option<&'a [u8]>,
    /// `IN ROLE`: the new role becomes a member of these roles.
    pub in_roles: Vec<&'a [u8]>,
    /// `ROLE`: these roles become members of the new role.
    pub roles: Vec<&'a [u8]>,
    /// `ADMIN`: like `roles`, with the admin option.
    pub admin_roles: Vec<&'a [u8]>,
    /// `ALTER ROLE ... RENAME TO`.
    pub rename: Option<&'a [u8]>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct CreateRoleSyntax<'a> {
    pub name: &'a [u8],
    /// `CREATE USER` is `CREATE ROLE ... LOGIN`.
    pub login: bool,
    pub options: RoleOptionsSyntax<'a>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct AlterRoleSyntax<'a> {
    pub name: &'a [u8],
    pub rename: Option<&'a [u8]>,
    pub options: RoleOptionsSyntax<'a>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct DropRoleSyntax<'a> {
    pub names: Vec<&'a [u8]>,
    pub if_exists: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RoleMutation {
    Grant {
        with_admin_option: bool,
    },
    Revoke {
        admin_option_for: bool,
        cascade: bool,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub struct RoleMembershipSyntax<'a> {
    pub mutation: RoleMutation,
    pub roles: Vec<&'a [u8]>,
    pub members: Vec<&'a [u8]>,
    pub granted_by: Option<&'a [u8]>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PrivilegeSyntax<'a> {
    pub name: &'a [u8],
    pub columns: Vec<&'a [u8]>,
}

pub enum PrivilegeObjectSyntax<'a> {
    Tables(Vec<TableNameSyntax<'a>>),
    Schemas(Vec<&'a [u8]>),
    Databases(Vec<&'a [u8]>),
    AllTablesInSchemas(Vec<&'a [u8]>),
    /// `ALTER DEFAULT PRIVILEGES ... ON TABLES`.
    DefaultTables,
    /// `ALTER DEFAULT PRIVILEGES ... ON SCHEMAS`.
    DefaultSchemas,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PrivilegeMutation {
    Grant {
        with_grant_option: bool,
    },
    Revoke {
        grant_option_for: bool,
        cascade: bool,
    },
}

pub struct PrivilegeChangeSyntax<'a> {
    pub mutation: PrivilegeMutation,
    pub privileges: Vec<PrivilegeSyntax<'a>>,
    pub object: PrivilegeObjectSyntax<'a>,
    pub grantees: Vec<Grantee<'a>>,
    pub granted_by: Option<&'a [u8]>,
}

pub struct DefaultPrivilegesSyntax<'a> {
    pub role: Option<&'a [u8]>,
    pub schemas: Vec<&'a [u8]>,
    pub change: PrivilegeChangeSyntax<'a>,
}

pub enum DclSyntax<'a> {
    CreateRole(CreateRoleSyntax<'a>),
    AlterRole(AlterRoleSyntax<'a>),
    DropRole(DropRoleSyntax<'a>),
    Membership(RoleMembershipSyntax<'a>),
    Privileges(PrivilegeChangeSyntax<'a>),
    DefaultPrivileges(DefaultPrivilegesSyntax<'a>),
}

/// `SET ROLE`, `SET SESSION AUTHORIZATION` and their `RESET` forms.
#[derive(Debug, PartialEq, Eq)]
pub struct RoleActivationSyntax<'a> {
    pub session_authorization: bool,
    pub local: bool,
    /// The `RESET` form of the statement.
    pub reset: bool,
    /// `None` is `SET ROLE NONE`, `SET SESSION AUTHORIZATION DEFAULT`
    /// or `RESET`.
    pub role: Option<&'a [u8]>,
}

const REDUNDANT: &str = "conflicting or redundant options";

fn child<'a>(node: &'a Node, kind: Kind) -> Option<&'a Node> {
    node.children.iter().find(|child| child.kind == kind)
}

fn list<'a>(node: &'a Node, kind: Kind) -> &'a [Node] {
    child(node, kind).map_or(&[], |list| list.children.as_slice())
}

fn names(nodes: &[Node]) -> Vec<&[u8]> {
    nodes.iter().map(Node::as_text).collect()
}

fn string(node: &Node) -> Option<&[u8]> {
    let literal = node.literal()?;
    (literal.kind == LiteralKind::String).then_some(literal.text)
}

fn grantees(node: &Node) -> Vec<Grantee<'_>> {
    list(node, Kind::PgGrantees)
        .iter()
        .map(|node| {
            if node.kind == Kind::PgPublic {
                Grantee::Public
            } else {
                Grantee::Role(node.as_text())
            }
        })
        .collect()
}

fn granted_by(node: &Node) -> Option<&[u8]> {
    child(node, Kind::PgGrantedBy).map(|by| by.children[0].as_text())
}

fn privilege(node: &Node) -> PrivilegeSyntax<'_> {
    PrivilegeSyntax {
        name: node.as_text(),
        columns: names(list(node, Kind::ColumnList)),
    }
}

fn privileges(node: &Node) -> Vec<PrivilegeSyntax<'_>> {
    list(node, Kind::Privileges).iter().map(privilege).collect()
}

fn privilege_object(node: &Node) -> PrivilegeObjectSyntax<'_> {
    let target = child(node, Kind::PgPrivilegeTarget).expect("privilege target");
    match target.value {
        0 if target.children.is_empty() => PrivilegeObjectSyntax::DefaultTables,
        0 => PrivilegeObjectSyntax::Tables(
            target
                .children
                .iter()
                .map(TableNameSyntax::from_relation)
                .collect(),
        ),
        1 if target.children.is_empty() => PrivilegeObjectSyntax::DefaultSchemas,
        1 => PrivilegeObjectSyntax::Schemas(names(&target.children)),
        2 => PrivilegeObjectSyntax::Databases(names(&target.children)),
        _ => PrivilegeObjectSyntax::AllTablesInSchemas(names(&target.children)),
    }
}

fn privilege_change(node: &Node) -> PrivilegeChangeSyntax<'_> {
    let option = node.value & 1 != 0;
    let mutation = match node.kind {
        Kind::PgGrant => PrivilegeMutation::Grant {
            with_grant_option: option,
        },
        _ => PrivilegeMutation::Revoke {
            grant_option_for: option,
            cascade: node.value & 2 != 0,
        },
    };
    PrivilegeChangeSyntax {
        mutation,
        privileges: privileges(node),
        object: privilege_object(node),
        grantees: grantees(node),
        granted_by: granted_by(node),
    }
}

fn membership(node: &Node) -> RoleMembershipSyntax<'_> {
    let option = node.value & 1 != 0;
    let mut lists = node
        .children
        .iter()
        .filter(|child| child.kind == Kind::PgRoleList)
        .map(|list| list.children.as_slice());
    let roles = lists.next().expect("granted roles");
    let members = lists.next().expect("member roles");
    RoleMembershipSyntax {
        mutation: match node.kind {
            Kind::PgGrantRole => RoleMutation::Grant {
                with_admin_option: option,
            },
            _ => RoleMutation::Revoke {
                admin_option_for: option,
                cascade: node.value & 2 != 0,
            },
        },
        roles: names(roles),
        members: names(members),
        granted_by: granted_by(node),
    }
}

impl RoleOptionsSyntax<'_> {
    fn set(target: &mut Option<bool>, value: bool) -> Result<(), &'static str> {
        if target.is_some() {
            return Err(REDUNDANT);
        }
        *target = Some(value);
        Ok(())
    }
}

fn role_options<'a>(statement: &'a Node) -> Result<RoleOptionsSyntax<'a>, &'static str> {
    let mut options = RoleOptionsSyntax::default();
    for option in statement
        .children
        .iter()
        .filter(|child| child.kind == Kind::PgRoleOption)
    {
        let value = option.value != 0;
        match option.text.as_str() {
            "superuser" => RoleOptionsSyntax::set(&mut options.superuser, value)?,
            "createdb" => RoleOptionsSyntax::set(&mut options.create_db, value)?,
            "createrole" => RoleOptionsSyntax::set(&mut options.create_role, value)?,
            "inherit" => RoleOptionsSyntax::set(&mut options.inherit, value)?,
            "login" => RoleOptionsSyntax::set(&mut options.login, value)?,
            "replication" => RoleOptionsSyntax::set(&mut options.replication, value)?,
            "bypassrls" => RoleOptionsSyntax::set(&mut options.bypass_rls, value)?,
            "connlimit" => {
                if options.connlimit.is_some() {
                    return Err(REDUNDANT);
                }
                let literal = option.children[0].literal().ok_or("connection limit")?;
                if literal.kind != LiteralKind::Integer {
                    return Err("connection limit");
                }
                let limit = i64::try_from(literal.integer).map_err(|_| "connection limit")?;
                options.connlimit = Some(if value { -limit } else { limit });
            }
            "password" => {
                if options.password.is_some() {
                    return Err(REDUNDANT);
                }
                let node = &option.children[0];
                options.password =
                    Some((node.kind != Kind::Missing).then(|| string(node)).flatten());
            }
            "valid_until" => {
                if options.valid_until.is_some() {
                    return Err(REDUNDANT);
                }
                options.valid_until = Some(string(&option.children[0]).ok_or("valid until")?);
            }
            "in_role" => options.in_roles = names(&option.children[0].children),
            "role" => options.roles = names(&option.children[0].children),
            "admin" => options.admin_roles = names(&option.children[0].children),
            "rename" => options.rename = Some(option.children[0].as_text()),
            // PostgreSQL accepts SYSID for compatibility and ignores it.
            "sysid" => {}
            _ => unreachable!("role option"),
        }
    }
    Ok(options)
}

impl Node {
    /// Read a PostgreSQL `DCL` statement. `Ok(None)` means the node is not
    /// one. Repeated options fail the way PostgreSQL reports them.
    pub fn pg_dcl(&self) -> Result<Option<DclSyntax<'_>>, &'static str> {
        let first = || self.children.first().expect("role statement operand");
        Ok(Some(match self.kind {
            Kind::PgCreateRole => DclSyntax::CreateRole(CreateRoleSyntax {
                name: first().as_text(),
                login: self.value != 0,
                options: role_options(self)?,
            }),
            Kind::PgAlterRole => {
                let mut options = role_options(self)?;
                DclSyntax::AlterRole(AlterRoleSyntax {
                    name: first().as_text(),
                    rename: options.rename.take(),
                    options,
                })
            }
            Kind::PgDropRole => DclSyntax::DropRole(DropRoleSyntax {
                names: names(&first().children),
                if_exists: child(self, Kind::IfExists).is_some(),
            }),
            Kind::PgGrantRole | Kind::PgRevokeRole => DclSyntax::Membership(membership(self)),
            Kind::PgGrant | Kind::PgRevoke => DclSyntax::Privileges(privilege_change(self)),
            Kind::PgAlterDefaultPrivileges => {
                let [role, schemas, change] = self.children.as_slice() else {
                    return Err("default privileges");
                };
                DclSyntax::DefaultPrivileges(DefaultPrivilegesSyntax {
                    role: (role.kind == Kind::PgForRole).then(|| role.children[0].as_text()),
                    schemas: names(&schemas.children),
                    change: privilege_change(change),
                })
            }
            _ => return Ok(None),
        }))
    }

    /// `SET ROLE`, `SET SESSION AUTHORIZATION`, or their `RESET` forms.
    pub fn pg_role_activation(&self) -> Option<RoleActivationSyntax<'_>> {
        matches!(self.kind, Kind::PgSetRole | Kind::PgSetSessionAuthorization).then(|| {
            RoleActivationSyntax {
                session_authorization: self.kind == Kind::PgSetSessionAuthorization,
                local: self.value & 1 != 0,
                reset: self.value & 2 != 0,
                role: self.children.first().map(Node::as_text),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{parse, ParseMode, Parsed, SqlMode, StackBounds};

    fn parsed(sql: &str, postgres: bool) -> Parsed {
        parse(
            sql.as_bytes(),
            SqlMode {
                postgres,
                ansi_quotes: postgres,
                ..SqlMode::default()
            },
            ParseMode::Sql,
            StackBounds {
                low: 0,
                high: usize::MAX,
            },
        )
        .unwrap_or_else(|failure| panic!("{sql}: {failure:?}"))
    }

    fn dcl(sql: &str) -> DclSyntax<'static> {
        Box::leak(Box::new(parsed(sql, true)))
            .root()
            .pg_dcl()
            .unwrap()
            .unwrap()
    }

    fn root(sql: &str, postgres: bool) -> &'static Node {
        Box::leak(Box::new(parsed(sql, postgres))).root()
    }

    fn bytes<'a>(parts: &[&'a str]) -> Vec<&'a [u8]> {
        parts.iter().map(|part| part.as_bytes()).collect()
    }

    #[test]
    fn create_role_reads_every_option() {
        let DclSyntax::CreateRole(create) = dcl(
            "CREATE ROLE Alice WITH LOGIN PASSWORD 'secret' VALID UNTIL '2027-01-01' \
             CONNECTION LIMIT 3 IN ROLE r1, r2 ROLE r3 ADMIN r4, r5 SYSID 100 NOINHERIT",
        ) else {
            panic!("create role");
        };
        assert_eq!(create.name, b"alice");
        assert!(!create.login);
        assert_eq!(
            create.options,
            RoleOptionsSyntax {
                login: Some(true),
                inherit: Some(false),
                connlimit: Some(3),
                password: Some(Some(b"secret".as_slice())),
                valid_until: Some(b"2027-01-01".as_slice()),
                in_roles: bytes(&["r1", "r2"]),
                roles: bytes(&["r3"]),
                admin_roles: bytes(&["r4", "r5"]),
                ..RoleOptionsSyntax::default()
            }
        );
    }

    #[test]
    fn create_user_implies_login() {
        let DclSyntax::CreateRole(create) = dcl("CREATE USER bob") else {
            panic!("create user");
        };
        assert!(create.login);
        assert_eq!(create.options, RoleOptionsSyntax::default());
    }

    #[test]
    fn redundant_options_fail_like_postgresql() {
        let statement = root("CREATE ROLE x LOGIN NOLOGIN", true);
        assert!(matches!(
            statement.pg_dcl(),
            Err("conflicting or redundant options")
        ));
        let statement = root("ALTER ROLE x PASSWORD NULL", true);
        let DclSyntax::AlterRole(alter) = statement.pg_dcl().unwrap().unwrap() else {
            panic!("alter role");
        };
        assert_eq!(alter.options.password, Some(None));
    }

    #[test]
    fn alter_role_renames_and_sets_options() {
        let statement = root("ALTER ROLE bob RENAME TO Robert", true);
        let DclSyntax::AlterRole(alter) = statement.pg_dcl().unwrap().unwrap() else {
            panic!("alter role");
        };
        assert_eq!(alter.name, b"bob");
        assert_eq!(alter.rename, Some(b"robert".as_slice()));
        assert_eq!(alter.options, RoleOptionsSyntax::default());
        let DclSyntax::AlterRole(alter) =
            dcl("ALTER USER bob WITH PASSWORD NULL SUPERUSER CONNECTION LIMIT -1")
        else {
            panic!("alter user");
        };
        assert_eq!(alter.rename, None);
        assert_eq!(alter.options.superuser, Some(true));
        assert_eq!(alter.options.connlimit, Some(-1));
        assert_eq!(alter.options.password, Some(None));
    }

    #[test]
    fn drop_role_lists_names() {
        let DclSyntax::DropRole(drop) = dcl("DROP ROLE IF EXISTS a, b") else {
            panic!("drop role");
        };
        assert!(drop.if_exists);
        assert_eq!(drop.names, bytes(&["a", "b"]));
        let DclSyntax::DropRole(drop) = dcl("DROP USER a") else {
            panic!("drop user");
        };
        assert!(!drop.if_exists);
    }

    #[test]
    fn role_membership_grant_and_revoke() {
        let DclSyntax::Membership(grant) =
            dcl("GRANT ROLE r1, r2 TO m1, m2 WITH ADMIN OPTION GRANTED BY root")
        else {
            panic!("grant role");
        };
        assert_eq!(
            grant.mutation,
            RoleMutation::Grant {
                with_admin_option: true
            }
        );
        assert_eq!(grant.roles, bytes(&["r1", "r2"]));
        assert_eq!(grant.members, bytes(&["m1", "m2"]));
        assert_eq!(grant.granted_by, Some(b"root".as_slice()));
        let DclSyntax::Membership(revoke) = dcl("REVOKE ADMIN OPTION FOR r1 FROM m1 CASCADE")
        else {
            panic!("revoke role");
        };
        assert_eq!(
            revoke.mutation,
            RoleMutation::Revoke {
                admin_option_for: true,
                cascade: true
            }
        );
        assert_eq!(revoke.granted_by, None);
    }

    #[test]
    fn object_privileges_carry_columns_targets_and_options() {
        let DclSyntax::Privileges(grant) = dcl(
            "GRANT SELECT (id, name), INSERT, UPDATE (id) ON TABLE s.t1, t2 TO public, alice WITH GRANT OPTION",
        ) else {
            panic!("grant");
        };
        assert_eq!(
            grant.mutation,
            PrivilegeMutation::Grant {
                with_grant_option: true
            }
        );
        let columns = |index: usize| grant.privileges[index].columns.clone();
        assert_eq!(
            grant.privileges.iter().map(|p| p.name).collect::<Vec<_>>(),
            [b"select".as_slice(), b"insert", b"update"]
        );
        assert_eq!(columns(0), bytes(&["id", "name"]));
        assert!(columns(1).is_empty());
        assert_eq!(columns(2), bytes(&["id"]));
        let PrivilegeObjectSyntax::Tables(tables) = grant.object else {
            panic!("tables");
        };
        assert_eq!(tables[0].schema.map(Node::as_text), Some(b"s".as_slice()));
        assert_eq!(tables[0].table.as_text(), b"t1");
        assert!(tables[1].schema.is_none());
        assert_eq!(grant.grantees, [Grantee::Public, Grantee::Role(b"alice")]);

        let DclSyntax::Privileges(revoke) =
            dcl("REVOKE GRANT OPTION FOR ALL PRIVILEGES ON SCHEMA s1, s2 FROM public CASCADE")
        else {
            panic!("revoke schema");
        };
        assert_eq!(
            revoke.mutation,
            PrivilegeMutation::Revoke {
                grant_option_for: true,
                cascade: true
            }
        );
        assert_eq!(revoke.privileges.len(), 1);
        assert_eq!(revoke.privileges[0].name, b"all");
        assert!(
            matches!(revoke.object, PrivilegeObjectSyntax::Schemas(names) if names == bytes(&["s1", "s2"]))
        );

        let DclSyntax::Privileges(grant) = dcl("GRANT CONNECT, TEMP ON DATABASE db1 TO alice")
        else {
            panic!("grant database");
        };
        assert!(
            matches!(grant.object, PrivilegeObjectSyntax::Databases(names) if names == bytes(&["db1"]))
        );
        assert_eq!(grant.privileges[1].name, b"temporary");

        let DclSyntax::Privileges(grant) = dcl("GRANT SELECT ON ALL TABLES IN SCHEMA s TO alice")
        else {
            panic!("grant all tables");
        };
        assert!(
            matches!(grant.object, PrivilegeObjectSyntax::AllTablesInSchemas(names) if names == bytes(&["s"]))
        );
    }

    #[test]
    fn default_privileges_scope_the_change() {
        let DclSyntax::DefaultPrivileges(default) = dcl(
            "ALTER DEFAULT PRIVILEGES FOR ROLE alice IN SCHEMA s1, s2 GRANT SELECT ON TABLES TO bob WITH GRANT OPTION",
        ) else {
            panic!("default privileges");
        };
        assert_eq!(default.role, Some(b"alice".as_slice()));
        assert_eq!(default.schemas, bytes(&["s1", "s2"]));
        assert!(matches!(
            default.change.object,
            PrivilegeObjectSyntax::DefaultTables
        ));
        assert_eq!(default.change.grantees, [Grantee::Role(b"bob")]);
        let DclSyntax::DefaultPrivileges(default) =
            dcl("ALTER DEFAULT PRIVILEGES REVOKE USAGE ON SCHEMAS FROM PUBLIC RESTRICT")
        else {
            panic!("default privileges");
        };
        assert_eq!(default.role, None);
        assert!(default.schemas.is_empty());
        assert!(matches!(
            default.change.object,
            PrivilegeObjectSyntax::DefaultSchemas
        ));
        assert_eq!(default.change.grantees, [Grantee::Public]);
    }

    #[test]
    fn role_activation_forms() {
        let statement = root("SET LOCAL ROLE Alice", true);
        let activation = statement.pg_role_activation().unwrap();
        assert!((!activation.session_authorization && activation.local));
        assert_eq!(activation.role, Some(b"alice".as_slice()));
        let statement = root("SET ROLE NONE", true);
        assert!(statement.pg_role_activation().unwrap().role.is_none());
        let reset = root("RESET ROLE", true).pg_role_activation().unwrap();
        assert!(reset.reset && reset.role.is_none());
        let statement = root("SET SESSION AUTHORIZATION DEFAULT", true);
        let activation = statement.pg_role_activation().unwrap();
        assert!(activation.session_authorization && !activation.reset);
        assert!(activation.role.is_none());
        let statement = root("RESET SESSION AUTHORIZATION", true);
        let activation = statement.pg_role_activation().unwrap();
        assert!(activation.session_authorization && activation.reset);
    }

    #[test]
    fn identity_keywords_name_pg_catalog_functions() {
        for (sql, name) in [
            ("SELECT current_user", "current_user"),
            ("SELECT CURRENT_ROLE", "current_user"),
            ("SELECT user", "current_user"),
            ("SELECT session_user", "session_user"),
            ("SELECT pg_catalog.current_user", "current_user"),
        ] {
            let statement = root(sql, true);
            let (_, function, args) = statement
                .as_query()
                .unwrap()
                .projections()
                .next()
                .unwrap()
                .expression()
                .as_node()
                .function_call()
                .unwrap();
            assert_eq!(function, name, "{sql}");
            assert!(args.is_empty(), "{sql}");
        }
    }

    #[test]
    fn mysql_mode_keeps_the_account_statements() {
        let statement = root("CREATE ROLE r1", false);
        assert_eq!(statement.kind(), Kind::CreateRole);
        assert!(matches!(statement.pg_dcl(), Ok(None)));
        let statement = root("GRANT SELECT ON t TO 'u'@'%'", false);
        assert_eq!(statement.kind(), Kind::Grant);
        assert!(matches!(statement.pg_dcl(), Ok(None)));
        let statement = root("SET ROLE DEFAULT", false);
        assert_eq!(statement.kind(), Kind::SetRole);
        assert!(statement.pg_role_activation().is_none());
    }
}
