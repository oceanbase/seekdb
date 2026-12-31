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

//! Concurrent sessions of each login role.

use super::LoginRole;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// Live sessions by login role OID. A renamed role keeps its sessions, and a
/// new role that reuses a dropped name starts from zero.
#[derive(Default)]
pub struct LoginSlots(Mutex<HashMap<u32, usize>>);

/// A session's place in the count, returned on drop.
pub struct LoginSlot {
    slots: Arc<LoginSlots>,
    role: u32,
}

impl LoginSlots {
    /// Take a slot unless the role has reached its limit. Checking and counting
    /// under one lock keeps racing logins from sharing the last slot.
    ///
    /// Unlimited roles and superusers are counted too. Their sessions use up
    /// capacity if the role is limited or demoted later.
    ///
    /// `login` may be stale by now. The caller confirms its limit afterwards.
    pub fn reserve(self: &Arc<Self>, login: &LoginRole) -> Option<LoginSlot> {
        storage_row::catalog_pause("reserve");
        let mut live = self.0.lock().unwrap();
        let used = live.get(&login.id).copied().unwrap_or_default();
        if !login.superuser && login.connection_limit.is_some_and(|limit| used >= limit) {
            return None;
        }
        live.insert(login.id, used + 1);
        Some(LoginSlot {
            slots: Arc::clone(self),
            role: login.id,
        })
    }
}

impl Drop for LoginSlot {
    fn drop(&mut self) {
        let mut live = self.slots.0.lock().unwrap();
        if let Some(used) = live.get_mut(&self.role) {
            *used -= 1;
            if *used == 0 {
                live.remove(&self.role);
            }
        }
    }
}
