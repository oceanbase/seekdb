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

use super::{ClusterCatalog, DatabaseId, Error, Result};
use catalog_storage::Bootstrap;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// Session admission and database retirement share the same lifetime fence.
/// Catalog I/O never holds the directory mutex.
#[derive(Default)]
pub struct Directory {
    state: Mutex<HashMap<String, Admission>>,
    roles: Mutex<HashMap<u32, usize>>,
    disconnected: std::sync::Condvar,
}

enum Admission {
    Connected(usize),
    Dropping,
}

pub struct Connection {
    guard: AdmissionGuard,
    login: Option<u32>,
    pub(super) db: DatabaseId,
}

impl Connection {
    pub fn name(&self) -> &str {
        &self.guard.name
    }

    /// Count the authenticated role across all databases, even if it is
    /// currently unlimited. ALTER ROLE can lower its limit while it is online.
    pub fn admit_role(&mut self, role: &super::LoginRole) -> Result<()> {
        if self.login.is_some() { return Err(Error::InvalidCatalog); }
        let mut roles = self.guard.directory.roles.lock().unwrap();
        let active = roles.get(&role.id).copied().unwrap_or(0);
        if !role.superuser && role.connection_limit >= 0 && active >= role.connection_limit.try_into()? {
            return Err(Error::RoleConnectionLimit(role.name.clone()));
        }
        roles.insert(role.id, active + 1);
        self.login = Some(role.id);
        Ok(())
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        let Some(id) = self.login else { return };
        let mut roles = self.guard.directory.roles.lock().unwrap();
        if let Some(active) = roles.get_mut(&id) {
            *active -= 1;
            if *active == 0 { roles.remove(&id); }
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
        Ok(Connection { guard, db, login: None })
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
