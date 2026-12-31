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

//! Role definitions and the lifecycle of objects owned by a role.
use crate::host::{Effects, StatementOptions};
use crate::notices::{report_dropped, Notices};
use crate::{Ddl, DropBehavior};
use catalog_storage::SchemaChange;
use parser::{Node, NodeKind, RoleSpec};
use sql_error::{Diagnostic, SqlState};

pub(crate) enum Role<'sql> {
    Define {
        name: &'sql str,
        syntax: parser::RoleDefinition<'sql>,
        alter: bool,
    },
    Comment(&'sql str, Option<&'sql str>),
    Rename {
        name: &'sql str,
        dest: &'sql str,
    },
    Drop {
        names: Vec<&'sql str>,
        if_exists: bool,
    },
    DropOwned(Vec<RoleSpec<'sql>>, DropBehavior),
    ReassignOwned(Vec<RoleSpec<'sql>>, RoleSpec<'sql>),
}

impl<'sql> Role<'sql> {
    pub(crate) fn definition(node: &'sql Node) -> error::Result<Self> {
        let name = std::str::from_utf8(node.as_text())?;
        let syntax = node.role_definition().ok_or_else(sql_error::syntax)?;
        if syntax.replication.is_some() {
            return Err(sql_error::unsupported());
        }
        Ok(Self::Define {
            name,
            syntax,
            alter: node.kind() == NodeKind::PgAlterRole,
        })
    }

    pub(crate) fn execute(
        self,
        ddl: &Ddl<'_, impl SchemaChange>,
        runtime: &impl Effects,
        env: &StatementOptions<'_>,
        notices: &mut Notices,
    ) -> error::Result<&'static str> {
        let tag = match self {
            Self::Define {
                name,
                syntax,
                alter,
            } => {
                if let Some(limit) = syntax.connection_limit.filter(|&limit| limit < -1) {
                    return Err(Diagnostic::error(
                        SqlState::INVALID_PARAMETER_VALUE,
                        format!("invalid connection limit: {limit}"),
                    )
                    .into());
                }
                let options = catalog::RoleOptions {
                    login: syntax.login,
                    inherit: syntax.inherit,
                    superuser: syntax.superuser,
                    createrole: syntax.createrole,
                    createdb: syntax.createdb,
                    bypassrls: syntax.bypassrls,
                    connection_limit: syntax.connection_limit,
                    password: runtime.role_password(syntax.password, notices)?,
                };
                if alter {
                    ddl.execute_cluster(|edit| Ok(edit.alter_role(ddl.actor, name, options)?))?;
                    return Ok("ALTER ROLE");
                }
                if syntax.sysid {
                    notices.push((
                        SqlState::SUCCESSFUL_COMPLETION,
                        "SYSID can no longer be specified".into(),
                    ));
                }
                let mut definition = catalog::RoleDefinition {
                    name,
                    options,
                    self_grant: Default::default(),
                    admins: syntax.admins,
                    members: syntax.members,
                    parents: syntax.parents,
                };
                if let Some(options) = env.self_grant {
                    for option in options.split(',').map(str::trim) {
                        match option {
                            "set" => definition.self_grant.set = Some(true),
                            "inherit" => definition.self_grant.inherit = Some(true),
                            _ => {}
                        }
                    }
                }
                ddl.catalog
                    .lock_role_creation(&ddl.storage, ddl.actor, &definition)?;
                ddl.execute_cluster(|edit| Ok(edit.create_role(ddl.actor, definition)?))?;
                "CREATE ROLE"
            }
            Self::Comment(name, text) => {
                ddl.execute_cluster(|edit| Ok(edit.comment_role(ddl.actor, name, text)?))?;
                "COMMENT"
            }
            Self::Rename { name, dest } => {
                ddl.execute_cluster(|edit| {
                    Ok(edit.rename_role(ddl.actor, env.session_role, name, dest)?)
                })?;
                "ALTER ROLE"
            }
            Self::Drop { names, if_exists } => {
                let missing = ddl.storage.with_savepoint(|| {
                    Ok(ddl.catalog.drop_roles(
                        &ddl.storage,
                        ddl.actor,
                        env.session_role,
                        &names,
                        if_exists,
                        ddl.path,
                    )?)
                })?;
                for name in missing {
                    notices.push((
                        SqlState::SUCCESSFUL_COMPLETION,
                        format!(r#"role "{name}" does not exist, skipping"#),
                    ));
                }
                "DROP ROLE"
            }
            Self::DropOwned(roles, behavior) => {
                let roles = roles
                    .into_iter()
                    .map(|r| env.role_name(r))
                    .collect::<Vec<_>>();
                report_dropped(ddl.drop_owned(&roles, behavior)?, notices);
                "DROP OWNED"
            }
            Self::ReassignOwned(roles, target) => {
                let roles = roles
                    .into_iter()
                    .map(|r| env.role_name(r))
                    .collect::<Vec<_>>();
                ddl.reassign_owned(&roles, env.role_name(target))?;
                "REASSIGN OWNED"
            }
        };
        Ok(tag)
    }
}

impl<S: SchemaChange> Ddl<'_, S> {
    fn reassign_owned(&self, roles: &[&str], to: &str) -> error::Result<()> {
        let initial = self.storage.view()?;
        let (sources, owner) = self
            .catalog
            .resolver(initial.as_ref())
            .reassign_role_ids(self.actor, roles, to)?;
        self.storage.with_savepoint(|| {
            // Each source has its own dependency scan. Do not open the next scan
            // until every object from this one has been processed.
            for source in sources {
                let objects = {
                    let snapshot = self.storage.view()?;
                    self.catalog
                        .edit(&self.storage, snapshot.as_ref())
                        .owned_objects(source, owner)?
                };
                for object in objects {
                    self.reassign_object(object, owner)?;
                }
            }
            Ok(())
        })
    }

    fn reassign_object(
        &self,
        object: catalog::ObjectAddress,
        owner: catalog::Oid,
    ) -> error::Result<()> {
        // A concurrent rename or catalog edit can invalidate the object view.
        // Retry the same class and OID without rebinding names or rescanning dependencies.
        for _ in 0..=8 {
            let result = self
                .execute_with_role_dependencies(|edit| Ok(edit.reassign_object(object, owner)?));
            if !matches!(
                result
                    .as_ref()
                    .err()
                    .and_then(|e| e.downcast_ref::<catalog::Error>()),
                Some(catalog::Error::Transaction(
                    error::transaction::Failure::StaleSchema
                ))
            ) {
                return result;
            }
        }
        Err(catalog::Error::TupleUpdated.into())
    }

    fn drop_owned(
        &self,
        roles: &[&str],
        behavior: catalog::DropBehavior,
    ) -> error::Result<Vec<String>> {
        self.storage
            .with_savepoint(|| {
                let roots =
                    self.catalog
                        .prepare_drop_owned(&self.storage, self.actor, self.path, roles)?;
                // CASCADE must see the staged ACL changes. Do not acquire the
                // general role barrier after taking the deletion locks.
                let snapshot = self.storage.view()?;
                let edit = self.catalog_edit(snapshot.as_ref())?;
                self.delete_with_notices(&edit, &roots, behavior, &mut [], self.path)
            })
            .map_err(|err| {
                // A whole-statement retry would bind new role OIDs and enlarge
                // the set of deletion targets after a concurrent catalog change.
                if matches!(
                    err.downcast_ref::<catalog::Error>(),
                    Some(catalog::Error::Transaction(
                        error::transaction::Failure::StaleSchema
                    ))
                ) {
                    catalog::Error::TupleUpdated.into()
                } else {
                    err
                }
            })
    }
}
