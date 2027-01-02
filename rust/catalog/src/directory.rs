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
    roles: Mutex<HashMap<u32, Arc<usize>>>,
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
    // 一次会话只在登录时占用一个角色名额，切换角色不会重新计数。
    pub fn admit_role<S, E>(
        &mut self,
        id: u32,
        read: impl FnMut() -> std::result::Result<(super::LoginRole, S), E>,
    ) -> std::result::Result<Option<(super::LoginRole, S)>, E> {
        assert!(self.role.is_none());
        let admitted = self.guard.directory.reserve_role(id, read)?;
        if admitted.is_some() {
            self.role = Some(id);
        }
        Ok(admitted)
    }

    pub fn name(&self) -> &str {
        &self.guard.name
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        if let Some(id) = self.role {
            self.guard.directory.release_role(id);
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
    // 目录读取期间不持锁。每次增减名额都更换该角色的计数对象，即使数量先减后增也能发现。
    fn reserve_role<S, E>(
        &self,
        id: u32,
        mut read: impl FnMut() -> std::result::Result<(super::LoginRole, S), E>,
    ) -> std::result::Result<Option<(super::LoginRole, S)>, E> {
        loop {
            let observed = self.roles.lock().unwrap().entry(id).or_default().clone();
            let result = read();
            let mut roles = self.roles.lock().unwrap();
            if !roles.get(&id).is_some_and(|now| Arc::ptr_eq(now, &observed)) {
                continue;
            }
            let count = *observed;
            if count == 0 {
                roles.remove(&id);
            }
            let (role, snapshot) = result?;
            assert_eq!(role.id, id);
            if !role.superuser && role.connection_limit >= 0 && count as i64 >= role.connection_limit {
                return Ok(None);
            }
            // 无限制时也计数，以便后续调低上限。
            roles.insert(id, Arc::new(count + 1));
            return Ok(Some((role, snapshot)));
        }
    }

    fn release_role(&self, id: u32) {
        let mut roles = self.roles.lock().unwrap();
        let count = *roles[&id];
        if count == 1 {
            roles.remove(&id);
        } else {
            roles.insert(id, Arc::new(count - 1));
        }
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

#[cfg(test)]
mod tests {
    use super::{super::LoginRole, Directory};

    fn role(limit: i64) -> LoginRole {
        LoginRole {
            id: 42,
            name: "limited".to_owned(),
            superuser: false,
            connection_limit: limit,
            verifier: None,
        }
    }

    #[test]
    fn admission_rechecks_after_release() {
        let directory = Directory::default();
        let first = directory.reserve_role(42, || Ok::<_, ()>((role(1), ()))).unwrap();
        assert!(first.is_some());
        let mut attempts = 0;
        let second = directory.reserve_role(42, || {
            attempts += 1;
            if attempts == 1 {
                // 在第二个连接取得上限 1 的快照后，先提交上限 0，再释放唯一的名额。
                let stale = role(1);
                directory.release_role(42);
                Ok::<_, ()>((stale, ()))
            } else {
                Ok((role(0), ()))
            }
        }).unwrap();
        assert!(second.is_none());
        assert_eq!(attempts, 2);
        assert!(directory.roles.lock().unwrap().is_empty());
    }
}
