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

use super::{system_view, QueryRows, SavepointCommand, Session};
use crate::{rows::table_name, TableReference};
use catalog_types::Oid;
use std::sync::Arc;

/// A session identity: the role's OID, which a rename leaves unchanged,
/// and its name, which `$user` in the search path and the identity
/// functions report.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Identity {
    pub oid: Oid,
    pub name: Arc<str>,
}

pub(crate) const ROOT: Oid = Oid(10);

#[derive(Clone)]
struct Setting {
    application: Arc<str>,
    local_application: Option<Arc<str>>,
    session: Arc<[String]>,
    local: Option<Arc<[String]>>,
    /// `SESSION_USER`: the role the connection authenticated as, unless a
    /// superuser changed it with `SET SESSION AUTHORIZATION`.
    user: Identity,
    /// `SET ROLE`; `None` leaves the current role equal to the user.
    role: Option<Identity>,
    /// `SET LOCAL ROLE` until the transaction ends; the inner `None` is
    /// `SET LOCAL ROLE NONE`.
    local_role: Option<Option<Identity>>,
}

impl Default for Setting {
    fn default() -> Self {
        Self {
            application: Arc::from(""),
            local_application: None,
            session: Arc::new(["$user".into(), "public".into()]),
            local: None,
            user: Identity {
                oid: ROOT,
                name: Arc::from("root"),
            },
            role: None,
            local_role: None,
        }
    }
}

#[derive(Clone, Default)]
pub(crate) struct SessionEnvironment {
    value: Setting,
    before: Option<Setting>,
    savepoints: Vec<(Vec<u8>, Setting)>,
}

impl SessionEnvironment {
    pub(crate) fn names(&self) -> &Arc<[String]> {
        self.value.local.as_ref().unwrap_or(&self.value.session)
    }

    /// The session user: `SESSION_USER`.
    pub(crate) fn user(&self) -> &str {
        &self.value.user.name
    }

    /// The current role: `CURRENT_USER` and `CURRENT_ROLE`.
    pub(crate) fn role(&self) -> &str {
        let user = &self.value.user;
        match self.value.local_role.as_ref() {
            Some(Some(role)) => &role.name,
            Some(None) => &user.name,
            None => self.value.role.as_ref().map_or(&user.name, |role| &role.name),
        }
    }

    /// The current role by OID, which survives a rename.
    pub(crate) fn role_identity(&self) -> Identity {
        self.value
            .local_role
            .as_ref()
            .unwrap_or(&self.value.role)
            .as_ref()
            .unwrap_or(&self.value.user)
            .clone()
    }

    /// The session user by OID, which `RESET SESSION AUTHORIZATION` restores.
    pub(crate) fn user_identity(&self) -> Identity {
        self.value.user.clone()
    }

    pub(crate) fn search_path(&self) -> catalog::SearchPath<'_> {
        catalog::SearchPath::new(self.names(), self.role())
    }

    /// Apply `SET ROLE`; `None` is `SET ROLE NONE`.
    pub(crate) fn set_role(&mut self, role: Option<Identity>, local: bool, transaction: bool) {
        if transaction {
            self.before.get_or_insert_with(|| self.value.clone());
        }
        if local {
            self.value.local_role = Some(role);
        } else {
            self.value.role = role;
            self.value.local_role = None;
        }
    }

    /// Record the role the connection authenticated as.
    pub(super) fn authenticate(&mut self, user: Identity) {
        self.value.user = user;
        self.value.role = None;
        self.value.local_role = None;
    }

    /// Apply `SET SESSION AUTHORIZATION`: the role follows the new user.
    pub(crate) fn set_user(&mut self, user: Identity, transaction: bool) {
        if transaction {
            self.before.get_or_insert_with(|| self.value.clone());
        }
        self.value.user = user;
        self.value.role = None;
        self.value.local_role = None;
    }

    pub(super) fn path_setting(&self) -> String {
        self
            .names()
            .iter()
            .map(|s| {
                if s.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
                    && s.bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
                {
                    s.clone()
                } else {
                    format!("\"{}\"", s.replace('"', "\"\""))
                }
            })
            .collect::<Vec<_>>()
            .join(", ")
    }

    pub(super) fn show(&self) -> QueryRows {
        let value = system_view::text(self.path_setting());
        (
            vec![system_view::column(b"search_path", sql_types::Oid::TEXT)],
            vec![vec![value]],
        )
    }

    pub(super) fn set(
        &mut self,
        names: &[parser::Node],
        local: bool,
        transaction: bool,
    ) -> error::Result<()> {
        let path = if names.is_empty() {
            Setting::default().session
        } else {
            let mut path = Vec::new();
            for node in names {
                let value = std::str::from_utf8(node.as_text()).map_err(|_| sql_error::syntax())?;
                if value.contains('\0') {
                    return Err(sql_error::syntax());
                }
                path.push(value.to_owned());
            }
            path.into()
        };
        if transaction {
            self.before.get_or_insert_with(|| self.value.clone());
        }
        if local {
            self.value.local = Some(path);
        } else {
            self.value.session = path;
            self.value.local = None;
        }
        Ok(())
    }

    pub(super) fn application(&self) -> &str {
        self.value.local_application.as_deref().unwrap_or(&self.value.application)
    }

    pub(super) fn set_application(&mut self, value: &str, local: bool, transaction: bool) {
        if transaction {
            self.before.get_or_insert_with(|| self.value.clone());
        }
        if local {
            if transaction {
                self.value.local_application = Some(value.into());
            }
        } else {
            self.value.application = value.into();
            self.value.local_application = None;
        }
    }

    pub(super) fn last_savepoint(&self) -> Option<&[u8]> {
        self.savepoints.last().map(|(name, _)| name.as_slice())
    }

    pub(super) fn savepoint(&mut self, cmd: SavepointCommand<'_>) {
        let name = match cmd {
            SavepointCommand::Create(name) => {
                self.savepoints.push((name.to_vec(), self.value.clone()));
                return;
            }
            SavepointCommand::Rollback(name) | SavepointCommand::Release(name) => name,
        };
        if let Some(i) = self.savepoints.iter().rposition(|(key, _)| key == name) {
            if matches!(cmd, SavepointCommand::Rollback(_)) {
                self.value = self.savepoints[i].1.clone();
                self.savepoints.truncate(i + 1);
            } else {
                self.savepoints.truncate(i);
            }
        }
    }

    pub(super) fn finish(&mut self, commit: bool) {
        if let Some(old) = self.before.take() {
            if !commit {
                self.value = old;
            }
        }
        self.value.local = None;
        self.value.local_application = None;
        self.value.local_role = None;
        self.savepoints.clear();
    }
}

impl Session {
    pub(super) fn existing_name<'a>(
        &'a self,
        source: TableReference<'a>,
    ) -> error::Result<catalog::TableName<'a>> {
        let name = table_name(source)?;
        let tx = self.active.as_ref().ok_or_else(sql_error::invalid_row)?;
        let snapshot = self.instance.engine().catalog_snapshot(tx)?;
        let resolver = self.instance.catalog()?.resolver(&snapshot);
        let relation = resolver.with_search_path(self.instance.environment.search_path()).relation(name)?;
        relation.map(|r| r.name()).ok_or_else(|| catalog::Error::TableNotFound.into())
    }
}
