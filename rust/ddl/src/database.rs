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

//! Database options, access reservations and changes to the cluster catalog.
use crate::host::StatementOptions;
use crate::notices::{missing_object, Notices};
use crate::Ddl;
use catalog::SettingChange;
use parser::{Node, NodeKind};
use sql_error::{Diagnostic, SqlState};

/// SQL holds a rename reservation until the enclosing transaction ends.
/// A drop reservation lasts only for the execution of the statement.
pub enum DatabaseAccess<'sql> {
    Rename(&'sql str),
    Drop { name: &'sql str, force: bool },
}

impl DatabaseAccess<'_> {
    pub fn busy(&self) -> error::Error {
        if matches!(self, Self::Drop { force: true, .. }) {
            return Diagnostic::error(
                SqlState::FEATURE_NOT_SUPPORTED,
                "terminating active database connections is not supported",
            )
            .into();
        }
        Diagnostic::error(
            SqlState::OBJECT_IN_USE,
            "database is being accessed by other users",
        )
        .into()
    }
}

/// ALTER ROLE and ALTER DATABASE store defaults for future sessions.
/// Bind the parameter in the issuing session before opening a transaction.
pub struct SessionDefaults<'sql> {
    database: Option<&'sql str>,
    role: Option<&'sql str>,
    change: SettingChange<'sql>,
}

impl<'sql> SessionDefaults<'sql> {
    pub fn prepare(
        node: &'sql Node,
        bind: impl FnOnce(&'sql Node) -> error::Result<(&'sql str, Option<String>)>,
    ) -> error::Result<Self> {
        if node.kind() != NodeKind::AlterDefaults {
            return Err(sql_error::syntax());
        }
        let [database, role, action] = parser::setting_assignments(node) else {
            return Err(sql_error::syntax());
        };
        let name = |n: &'sql Node| {
            (n.kind() != NodeKind::Missing)
                .then(|| std::str::from_utf8(n.as_text()))
                .transpose()
                .map_err(|_| sql_error::syntax())
        };
        let database = name(database)?;
        let role = name(role)?;
        let change = if action.kind() == NodeKind::ResetParameter && action.as_text().eq_ignore_ascii_case(b"all") {
            SettingChange::ResetAll
        } else {
            match bind(action)? {
                (key, Some(value)) => SettingChange::Set(key, value),
                (key, None) => SettingChange::Reset(key),
            }
        };
        Ok(Self { database, role, change })
    }

    pub fn execute(self, ddl: &Ddl<'_, impl catalog_storage::SchemaChange>) -> error::Result<&'static str> {
        let tag = if self.role.is_some() { "ALTER ROLE" } else { "ALTER DATABASE" };
        let role = self.role.filter(|name| !name.eq_ignore_ascii_case("all"));
        ddl.catalog.lock_settings(&ddl.storage)?;
        ddl.execute_cluster(|catalog| {
            catalog.alter_defaults(self.database, role, self.change)?;
            Ok(tag)
        })
    }
}

pub(crate) enum Database<'sql> {
    Rename(&'sql str, &'sql str),
    Owner(&'sql str, parser::RoleSpec<'sql>),
    Create {
        name: &'sql str,
    },
    Drop {
        name: &'sql str,
        force: bool,
        if_exists: bool,
    },
}

impl<'sql> Database<'sql> {
    pub(crate) fn prepare(node: &'sql Node) -> error::Result<Self> {
        Ok(match node.kind() {
            NodeKind::PgDatabaseRename => {
                let (name, dest) = node.database_rename().ok_or_else(sql_error::syntax)?;
                Self::Rename(name, dest)
            }
            NodeKind::PgDatabaseLimit => return Err(sql_error::unsupported()),
            NodeKind::PgDatabaseOwner => {
                let (name, owner) = node.database_owner().ok_or_else(sql_error::syntax)?;
                Self::Owner(name, owner)
            }
            NodeKind::CreateDatabase => {
                // The catalog bootstraps a fresh UTF-8 database with C locale.
                for (kind, value) in node.database_options() {
                    let value = std::str::from_utf8(value).map_err(|_| sql_error::syntax())?;
                    match kind {
                        NodeKind::PgEncoding
                            if value.eq_ignore_ascii_case("utf8")
                                || value.eq_ignore_ascii_case("utf-8") => {}
                        NodeKind::PgLocaleProvider if value.eq_ignore_ascii_case("builtin")
                            || value.eq_ignore_ascii_case("libc") => {}
                        NodeKind::PgLocale | NodeKind::PgLcCollate | NodeKind::PgLcCtype
                            if matches!(value, "C" | "POSIX") => {}
                        NodeKind::PgTemplate if value == "template0" => {}
                        _ => return Err(sql_error::unsupported()),
                    }
                }
                Self::Create {
                    name: std::str::from_utf8(node.as_text())?,
                }
            }
            NodeKind::DropDatabase => {
                let syntax = node.drop_database().ok_or_else(sql_error::unsupported)?;
                Self::Drop {
                    force: syntax.force,
                    name: std::str::from_utf8(syntax.name).map_err(|_| sql_error::syntax())?,
                    if_exists: syntax.if_exists,
                }
            }
            _ => return Err(sql_error::syntax()),
        })
    }

    pub(crate) fn access(&self) -> error::Result<Option<DatabaseAccess<'sql>>> {
        match self {
            Self::Rename(name, _) if *name == catalog::DEFAULT_DATABASE => {
                Err(sql_error::unsupported())
            }
            Self::Rename(name, _) => Ok(Some(DatabaseAccess::Rename(name))),
            Self::Drop { name, force, .. } => Ok(Some(DatabaseAccess::Drop {
                name,
                force: *force,
            })),
            _ => Ok(None),
        }
    }

    pub(crate) fn execute(
        self,
        ddl: &Ddl<'_, impl catalog_storage::SchemaChange>,
        env: &StatementOptions<'_>,
        notices: &mut Notices,
    ) -> error::Result<&'static str> {
        Ok(match self {
            Self::Rename(name, dest) => {
                ddl.execute_with_role_dependencies(|edit| Ok(edit.rename_database(name, dest)?))?;
                "ALTER DATABASE"
            }
            Self::Owner(name, owner) => {
                let owner = env.role_name(owner);
                ddl.execute_with_role_dependencies(|edit| {
                    Ok(edit.change_database_owner(name, owner)?)
                })?;
                "ALTER DATABASE"
            }
            Self::Create { name } => {
                ddl.create_database(name)?;
                "CREATE DATABASE"
            }
            Self::Drop {
                name, if_exists, ..
            } => {
                if name == catalog::DEFAULT_DATABASE {
                    return Err(sql_error::unsupported());
                }
                if let Err(error) = ddl.drop_database(name) {
                    if !matches!(error.downcast_ref(), Some(catalog::Error::DatabaseNotFound)) {
                        return Err(error);
                    }
                    missing_object(
                        "database",
                        name,
                        SqlState::INVALID_CATALOG_NAME,
                        if_exists,
                        notices,
                    )?;
                }
                "DROP DATABASE"
            }
        })
    }
}

impl<S: catalog_storage::SchemaChange> Ddl<'_, S> {
    pub(crate) fn create_database(&self, name: &str) -> error::Result<()> {
        self.execute_cluster(|catalog| Ok(catalog.stage_create_database(self.actor, name)?))
    }

    pub(crate) fn drop_database(&self, name: &str) -> error::Result<()> {
        self.execute_cluster(|catalog| {
            let drop = self
                .catalog
                .lock_drop_targets(&self.storage, || catalog.prepare_drop_database(name))?;
            // Include settings committed while we waited for the selected row.
            let current = self.storage.view()?;
            // Retire the entire database, including its private metadata.
            // Its layout and sequence records need no individual tombstones.
            self.storage.retire(drop.tablets())?;
            Ok(catalog::ClusterCatalog
                .edit(&self.storage, current.as_ref())
                .stage_drop_database(drop)?)
        })
    }
}
