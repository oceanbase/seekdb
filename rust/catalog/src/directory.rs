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
    role: Option<u32>,
    pub(super) db: DatabaseId,
}

impl Connection {
    // 限额跨数据库共享，绑定登录时的角色 OID。无限制时也计数，以便后续调低上限。
    pub fn admit_role(&mut self, login: &super::LoginRole) -> bool {
        if let Some(id) = self.role {
            return id == login.id;
        }
        let mut roles = self.guard.directory.roles.lock().unwrap();
        let count = roles.get(&login.id).copied().unwrap_or_default();
        if !login.superuser && login.connection_limit >= 0 && count as i64 >= login.connection_limit {
            return false;
        }
        roles.insert(login.id, count + 1);
        self.role = Some(login.id);
        true
    }

    pub fn name(&self) -> &str {
        &self.guard.name
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        if let Some(id) = self.role {
            let mut roles = self.guard.directory.roles.lock().unwrap();
            if let Some(count) = roles.get_mut(&id) {
                *count -= 1;
                if *count == 0 {
                    roles.remove(&id);
                }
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
        Ok(Connection { guard, role: None, db })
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
