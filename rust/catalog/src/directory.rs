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

use super::{ClusterCatalog, DatabaseId, Error, LoginDefaults, LoginRole, Oid, Result, Role};
use catalog_storage::Bootstrap;
use sql_types::postgres::acl::Privileges;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// Session admission and database retirement share the same lifetime fence.
/// Catalog I/O never holds either directory mutex.
#[derive(Default)]
pub struct Directory {
    state: Mutex<HashMap<String, Admission>>,
    role_sessions: Mutex<HashMap<Oid, RoleSessions>>,
    disconnected: std::sync::Condvar,
}

enum Admission {
    Connected(usize),
    Dropping,
}

#[derive(Default)]
struct RoleSessions {
    active: i64,
    pending: usize,
    generation: u64,
}

enum Login {
    Pending(Oid),
    Active(Oid),
}

pub struct Connection {
    guard: AdmissionGuard,
    login: Option<Login>,
    pub(super) db: DatabaseId,
}

impl Connection {
    pub fn name(&self) -> &str {
        &self.guard.name
    }

    pub fn login(
        &mut self,
        engine: &impl Bootstrap,
        authenticated: Option<&LoginRole>,
        session_role: Oid,
    ) -> Result<(LoginDefaults, bool)> {
        assert!(self.login.is_none());
        let id = authenticated.map_or(session_role, |login| Oid(login.id));
        let defaults = self.catalog().login_defaults(&engine.current_view()?, id)?;
        let sessions = &self.guard.directory.role_sessions;
        // Pin the generation even if the last active connection goes away.
        let mut generation = {
            let mut roles = sessions.lock().unwrap();
            let state = roles.entry(id).or_default();
            state.pending += 1;
            self.login = Some(Login::Pending(id));
            state.generation
        };
        loop {
            let view = engine.current_view()?;
            let role = ClusterCatalog
                .shared(&view)
                .get::<Role>(id)?
                .ok_or(Error::LoginRoleChanged)?;
            // A rename, DROP/CREATE or password change invalidates the SCRAM proof.
            if authenticated.is_some_and(|login| {
                login.name != role.rolname || login.verifier != role.rolpassword
            }) {
                return Err(Error::LoginRoleChanged);
            }
            if role.rolcanlogin == 0 {
                return Err(Error::CannotLogin(role.rolname));
            }
            self.catalog()
                .local(&view)
                .require_database(id, Privileges::CONNECT)?;

            let mut roles = sessions.lock().unwrap();
            let state = roles.get_mut(&id).unwrap();
            // Never combine a newly freed slot with a limit from before the release.
            if state.generation != generation {
                generation = state.generation;
                continue;
            }
            let superuser = role.rolsuper != 0;
            if !superuser && role.rolconnlimit >= 0 && state.active >= role.rolconnlimit {
                return Err(Error::TooManyConnections(role.rolname));
            }
            // Count exempt logins too so a later ALTER sees all live sessions.
            state.pending -= 1;
            state.active += 1;
            state.generation += 1;
            self.login = Some(Login::Active(id));
            return Ok((defaults, superuser));
        }
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        let Some(Login::Pending(id) | Login::Active(id)) = self.login else {
            return;
        };
        let mut roles = self.guard.directory.role_sessions.lock().unwrap();
        let state = roles.get_mut(&id).unwrap();
        if matches!(self.login, Some(Login::Active(_))) {
            state.active -= 1;
            state.generation += 1;
        } else {
            state.pending -= 1;
        }
        if state.active == 0 && state.pending == 0 {
            roles.remove(&id);
        }
    }
}

pub struct AdmissionGuard {
    directory: Arc<Directory>,
    name: String,
}

impl AdmissionGuard {
    pub fn name(&self) -> &str {
        &self.name
    }
}

impl Directory {
    pub fn connect(self: &Arc<Self>, engine: &impl Bootstrap, name: &str) -> Result<Connection> {
        {
            let mut states = self.state.lock().unwrap();
            let Admission::Connected(count) = states
                .entry(name.to_owned())
                .or_insert(Admission::Connected(0))
            else {
                return Err(Error::DatabaseNotFound);
            };
            *count += 1;
        }
        let guard = AdmissionGuard {
            directory: self.clone(),
            name: name.to_owned(),
        };
        let snapshot = engine.current_view()?;
        let db = ClusterCatalog.shared(&snapshot).database(name)?.db;
        Ok(Connection {
            guard,
            db,
            login: None,
        })
    }
    pub fn start_drop(self: &Arc<Self>, name: &str) -> Option<AdmissionGuard> {
        // A client close and the next connection's DROP can arrive on
        // different workers. Give a closing session time to release its guard.
        let (mut states, _) = self
            .disconnected
            .wait_timeout_while(
                self.state.lock().unwrap(),
                std::time::Duration::from_millis(100),
                |states| matches!(states.get(name), Some(Admission::Connected(_))),
            )
            .unwrap();
        if states.contains_key(name) {
            return None;
        }
        states.insert(name.to_owned(), Admission::Dropping);
        Some(AdmissionGuard {
            directory: self.clone(),
            name: name.to_owned(),
        })
    }
}

impl Drop for AdmissionGuard {
    fn drop(&mut self) {
        let mut states = self.directory.state.lock().unwrap();
        if let Some(Admission::Connected(count)) = states.get_mut(&self.name) {
            *count -= 1;
            if *count != 0 {
                return;
            }
        }
        states.remove(&self.name);
        self.directory.disconnected.notify_all();
    }
}
