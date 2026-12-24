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

//! Resolve grantees, privileges and row policies before invoking catalog operations.
use crate::host::{StatementOptions, Expressions, Queries};
use crate::notices::*;
use crate::opclass;
use crate::Ddl;
use crate::notices::Notices;
use catalog_storage::SchemaChange;

pub(crate) fn policy(
    ddl: &Ddl<'_, impl SchemaChange>,
    runtime: &(impl Expressions + Queries),
    target: parser::TableNameSyntax<'_>,
    action: parser::PolicyAction<'_>,
    source: &[u8],
) -> error::Result<&'static str> {
    let snapshot = ddl.storage.view()?;
    let resolver = ddl.catalog.resolver(snapshot.as_ref()).with_search_path(ddl.path);
    let relation = resolver.relation(opclass::object_name(&target)?)?.ok_or(catalog::Error::TableNotFound)?;
    let name = relation.name();
    Ok(match action {
        parser::PolicyAction::Enable(enabled) => {
            ddl.set_row_security(name, enabled)?;
            "ALTER TABLE"
        }
        parser::PolicyAction::Force(forced) => {
            ddl.force_row_security(name, forced)?;
            "ALTER TABLE"
        }
        parser::PolicyAction::Drop(policy) => {
            ddl.drop_policy(name, std::str::from_utf8(policy)?)?;
            "DROP POLICY"
        }
        parser::PolicyAction::Create { name: policy, roles, using, check, command, permissive } => {
            if matches!(command, "r" | "d") && check.is_some() {
                return Err(sql_error::Diagnostic::error(
                    sql_error::SqlState::SYNTAX_ERROR,
                    "WITH CHECK cannot be applied to SELECT or DELETE",
                )
                .into());
            }
            if command == "a" && using.is_some() {
                return Err(sql_error::Diagnostic::error(
                    sql_error::SqlState::SYNTAX_ERROR,
                    "only WITH CHECK expression allowed for INSERT",
                )
                .into());
            }
            let table = relation.open()?;
            let mut ids = Vec::new();
            for role in roles {
                let user = std::str::from_utf8(role.as_text())?;
                ids.push(if user == "public" { catalog::Oid::INVALID } else { resolver.role_id(user)? });
            }
            if ids.is_empty() {
                ids.push(catalog::Oid::INVALID);
            }
            let bind = |node| {
                crate::expressions::bind_row(runtime, name, resolver, table.metadata(), node, crate::ExpressionUse::Policy)
            };
            let query;
            let check = if let Some(node) = check.filter(|n| n.contains_subquery()) {
                query = node.policy_query(target).ok_or_else(sql_error::unsupported)?;
                let tree = runtime.analyze_view(resolver, crate::command::QuerySource { node: &query, source })?;
                Some(catalog::PolicyCheck::Query(Box::new(tree)))
            } else {
                check.map(bind).transpose()?.map(catalog::PolicyCheck::Expression)
            };
            ddl.create_policy(
                name,
                std::str::from_utf8(policy)?,
                &ids,
                command,
                permissive,
                using.map(bind).transpose()?,
                check,
            )?;
            "CREATE POLICY"
        }
    })
}

pub(crate) fn privileges(
    ddl: &Ddl<'_, impl SchemaChange>,
    env: &StatementOptions<'_>,
    syntax: parser::RelationPrivileges<'_>,
    notices: &mut Notices,
) -> error::Result<&'static str> {
    use sql_types::postgres::acl::Privileges as Modes;
    let mut columns = Vec::new();
    if !syntax.column_privileges.is_empty() {
        if !matches!(syntax.target, parser::GrantTarget::Relations { sequence: false, .. }) {
            return Err(sql_error::unsupported());
        }
        for (mode, names) in syntax.column_privileges {
            let right = if mode == "all" {
                Modes::COLUMN
            } else {
                Modes::from_name(mode).ok_or_else(sql_error::unsupported)?
            };
            columns.extend(names.into_iter().map(|name| (name, right)));
        }
    }
    let rights = if syntax.privileges.as_slice() == ["all"] {
        // Resolve ALL per target. A grant can list tables and sequences.
        None
    } else {
        let mut rights = Modes::default();
        for mode in syntax.privileges {
            rights = rights.union(Modes::from_name(mode).ok_or_else(sql_error::unsupported)?);
        }
        Some(rights)
    };
    let grantor = match syntax.grantor {
        Some(role) => Some(
            ddl.catalog
                .resolver(ddl.storage.view()?.as_ref())
                .with_search_path(ddl.path)
                .role_id(env.role_name(role))?,
        ),
        None => None,
    };
    let change = if syntax.grant {
        catalog::PrivilegeChange::Grant { with_option: syntax.grant_option, grantor }
    } else {
        catalog::PrivilegeChange::Revoke { option_only: syntax.grant_option, cascade: syntax.cascade, grantor }
    };
    let tag = if syntax.grant { "GRANT" } else { "REVOKE" };
    let grantees = &syntax.grantees.into_iter().map(|role| env.role_name(role)).collect::<Vec<_>>();
    Ok(match syntax.target {
        parser::GrantTarget::Relations { sequence, schemas, names: targets } => {
            let mut names = Vec::new();
            for target in targets {
                let table = parser::TableReference {
                    schema: target.schema.map(parser::Node::as_text),
                    name: target.table.as_text(),
                };
                names.push(ddl.lookup_name(table)?);
            }
            let expanded = if schemas.is_empty() {
                Vec::new()
            } else {
                ddl.catalog
                    .resolver(ddl.storage.view()?.as_ref())
                    .with_search_path(ddl.path)
                    .relations_in_schemas(&schemas, sequence)?
            };
            for (schema, table) in &expanded {
                names.push(catalog::TableName { schema, table });
            }
            let warnings = ddl.change_relation_privileges(names, grantees, rights, &columns, change, sequence)?;
            for warning in warnings {
                use sql_error::SqlState;
                match warning {
                    catalog::GrantWarning::Sequence(name) => notices.warning(
                        SqlState::INVALID_GRANT_OPERATION,
                        format!(r#"sequence "{name}" only supports USAGE, SELECT, and UPDATE privileges"#),
                    ),
                    catalog::GrantWarning::Restricted { relation, column, empty } => {
                        let (code, action) = if syntax.grant {
                            (SqlState::PRIVILEGE_NOT_GRANTED, "were granted")
                        } else {
                            (SqlState::PRIVILEGE_NOT_REVOKED, "could be revoked")
                        };
                        let amount = if empty { "no" } else { "not all" };
                        let object = match column {
                            None => format!(r#""{relation}""#),
                            Some(col) => format!(r#"column "{col}" of relation "{relation}""#),
                        };
                        notices.warning(code, format!("{amount} privileges {action} for {object}"));
                    }
                }
            }
            tag
        }
        parser::GrantTarget::Functions(kind, target) => {
            let warnings =
                ddl.change_function_privileges(kind.label(), grantees, rights, change, |resolver| match target {
                    parser::FunctionTargets::Named(names) => names
                        .into_iter()
                        .map(|name| crate::routine::grant_function(resolver, name, kind, notices))
                        .collect(),
                    parser::FunctionTargets::InSchemas(schemas) => {
                        Ok(resolver.functions_in_schemas(&schemas, kind)?)
                    }
                })?;
            notices.privilege_warnings(syntax.grant, warnings);
            tag
        }
        parser::GrantTarget::Types { domain, names } => {
            let warnings = ddl.change_type_privileges(domain, grantees, rights, change, |resolver| {
                names
                    .into_iter()
                    .map(|name| {
                        let schema = name.schema.map(|s| std::str::from_utf8(s.as_text())).transpose()?;
                        let label = std::str::from_utf8(name.table.as_text())?;
                        Ok(resolver
                            .type_oid(schema, label)?
                            .ok_or_else(|| catalog::Error::TypeNotFound(label.into()))?)
                    })
                    .collect()
            })?;
            notices.privilege_warnings(syntax.grant, warnings);
            tag
        }
        parser::GrantTarget::Scope { kind, names } => {
            let warnings = ddl.change_scope_privileges(acl_kind(kind)?, &names, grantees, rights, change)?;
            notices.privilege_warnings(syntax.grant, warnings);
            tag
        }
        parser::GrantTarget::Defaults { kind, owners, schemas } => {
            let owners = owners.into_iter().map(|r| env.role_name(r)).collect::<Vec<_>>();
            ddl.alter_default_privileges(&owners, &schemas, acl_kind(kind)?, grantees, rights, change)?;
            "ALTER DEFAULT PRIVILEGES"
        }
    })
}

pub(crate) fn membership(
    ddl: &Ddl<'_, impl SchemaChange>,
    env: &StatementOptions<'_>,
    syntax: parser::RoleMembership<'_>,
    notices: &mut Notices,
) -> error::Result<&'static str> {
    let options = catalog::MemberOptions { admin: syntax.admin, inherit: syntax.inherit, set: syntax.set };
    let change = if syntax.grant {
        catalog::MembershipChange::Grant(options)
    } else {
        catalog::MembershipChange::Revoke { options, cascade: syntax.cascade }
    };
    let grantor = syntax.grantor.map(|role| env.role_name(role));
    let request = catalog::MembershipRequest {
        roles: &syntax.roles,
        members: &syntax.members,
        change,
        grantor,
        group: syntax.group,
    };
    for notice in ddl.change_memberships(request)? {
        match notice {
            catalog::MembershipNotice::AlreadyGranted(message) => {
                notices.push((sql_error::SqlState::SUCCESSFUL_COMPLETION, message))
            }
            catalog::MembershipNotice::NotGranted(message) => {
                notices.warning(sql_error::SqlState::WARNING, message)
            }
        }
    }
    Ok(if syntax.group {
        "ALTER ROLE"
    } else if syntax.grant {
        "GRANT ROLE"
    } else {
        "REVOKE ROLE"
    })
}
