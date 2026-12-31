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

use super::{ClusterCatalog, DatabaseId, Error, LoginDefaults, Oid, Result, Role};
use catalog_storage::{Bootstrap, View};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// Session admission and database retirement share the same lifetime fence.
/// Catalog I/O never holds either directory mutex.
#[derive(Default)]
pub struct Directory {
    state: Mutex<HashMap<String, Admission>>,
    role_sessions: Mutex<HashMap<Oid, i64>>,
    disconnected: std::sync::Condvar,
}

enum Admission {
    Connected(usize),
    Dropping,
}

pub struct Connection {
    guard: AdmissionGuard,
    login_role: Option<Oid>,
    pub(super) db: DatabaseId,
}

impl Connection {
    pub fn name(&self) -> &str {
        &self.guard.name
    }

    pub fn login(&mut self, snapshot: &dyn View, id: Oid) -> Result<LoginDefaults> {
        assert!(self.login_role.is_none());
        let role = ClusterCatalog.shared(snapshot).require::<Role>(id)?;
        let defaults = self.catalog().login_defaults(snapshot, id)?;
        // Count even unlimited and exempt logins so a later ALTER sees all live sessions.
        let mut sessions = self.guard.directory.role_sessions.lock().unwrap();
        let active = sessions.get(&id).copied().unwrap_or(0);
        if role.rolsuper == 0 && role.rolconnlimit >= 0 && active >= role.rolconnlimit {
            return Err(Error::TooManyConnections(role.rolname));
        }
        sessions.insert(id, active + 1);
        self.login_role = Some(id);
        Ok(defaults)
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        if let Some(role) = self.login_role {
            let mut sessions = self.guard.directory.role_sessions.lock().unwrap();
            let active = sessions.get_mut(&role).unwrap();
            *active -= 1;
            if *active == 0 {
                sessions.remove(&role);
            }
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
            login_role: None,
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
