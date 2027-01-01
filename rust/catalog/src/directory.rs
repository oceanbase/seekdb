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
    pub(super) db: DatabaseId,
}

impl Connection {
    pub fn name(&self) -> &str {
        &self.guard.name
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

pub struct RoleConnectionGuard {
    directory: Arc<Directory>,
    role_id: u32,
}

impl Directory {
    /// Atomically check and reserve one connection slot for a login role OID.
    /// Superusers are exempt from enforcement but still counted so a later
    /// demotion sees active sessions.
    pub fn reserve_role_connection(
        self: &Arc<Self>,
        role_id: u32,
        limit: i32,
        exempt: bool,
    ) -> Option<RoleConnectionGuard> {
        let mut roles = self.roles.lock().unwrap();
        let count = roles.entry(role_id).or_insert(0);
        if !exempt && limit >= 0 && *count >= limit as usize {
            if *count == 0 {
                roles.remove(&role_id);
            }
            return None;
        }
        *count += 1;
        Some(RoleConnectionGuard {
            directory: self.clone(),
            role_id,
        })
    }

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
        Ok(Connection { guard, db })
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

impl Drop for RoleConnectionGuard {
    fn drop(&mut self) {
        let mut roles = self.directory.roles.lock().unwrap();
        if let Some(count) = roles.get_mut(&self.role_id) {
            *count -= 1;
            if *count == 0 {
                roles.remove(&self.role_id);
            }
        }
    }
}
