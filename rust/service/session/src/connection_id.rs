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

use std::collections::{hash_map::Entry, HashMap};
use std::num::NonZeroU32;
use std::sync::{LazyLock, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use table_access::lock_catalog::SessionLockOwner;

// Zero means unassigned, one is the fixed bootstrap session, and u32::MAX
// is the invalid-session sentinel in the transaction service.
const FIRST: u32 = 2;
const LAST: u32 = u32::MAX - 1;

struct ConnectionIds {
    next: u32,
    next_generation: u32,
    // The handshake reserves a number. Only an authenticated connection owns it.
    live: HashMap<u32, Option<u32>>,
}

impl ConnectionIds {
    fn reserve(&mut self) -> Option<NonZeroU32> {
        // Checking at most one more candidate than the number in use also
        // bounds a failed search when every usable ID is held.
        for _ in 0..=self.live.len().min((LAST - FIRST) as usize) {
            let id = self.next;
            self.next = if id == LAST { FIRST } else { id + 1 };
            if let Entry::Vacant(entry) = self.live.entry(id) {
                entry.insert(None);
                return NonZeroU32::new(id);
            }
        }
        None
    }

    fn activate(&mut self, id: NonZeroU32) {
        let generation = self.live.get_mut(&id.get()).expect("reserved connection");
        *generation = Some(self.next_generation);
        self.next_generation = (self.next_generation + 1) & SessionLockOwner::GENERATION_MASK;
    }

    fn owns_lock(&self, owner: SessionLockOwner) -> bool {
        self.live.get(&owner.connection_id) == Some(&Some(owner.generation))
    }
}

static IDS: LazyLock<Mutex<ConnectionIds>> = LazyLock::new(|| {
    let started = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    Mutex::new(ConnectionIds {
        next: FIRST,
        next_generation: started.as_micros() as u32 & SessionLockOwner::GENERATION_MASK,
        live: HashMap::new(),
    })
});

// A reservation crosses the handshake and, on login, moves into the Rust
// connection. Internal engine sessions reserve from the same numeric space.
pub struct ConnectionId(Option<NonZeroU32>);

impl ConnectionId {
    pub fn acquire() -> Self {
        Self(IDS.lock().unwrap().reserve())
    }

    pub fn value(&self) -> u32 {
        self.0.map_or(0, NonZeroU32::get)
    }

    pub(crate) fn activate(&self) {
        if let Some(id) = self.0 {
            IDS.lock().unwrap().activate(id);
        }
    }

    pub fn owns_lock(owner: SessionLockOwner) -> bool {
        IDS.lock().unwrap().owns_lock(owner)
    }
}

impl Drop for ConnectionId {
    fn drop(&mut self) {
        if let Some(id) = self.0 {
            IDS.lock().unwrap().live.remove(&id.get());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn wrap_skips_reserved_and_live_ids() {
        let mut ids = ConnectionIds {
            next: LAST,
            next_generation: 0,
            live: HashMap::from([(FIRST, None), (FIRST + 1, None)]),
        };
        assert_eq!(ids.reserve().unwrap().get(), LAST);
        assert_eq!(ids.reserve().unwrap().get(), FIRST + 2);
        ids.live.remove(&FIRST);
        ids.next = LAST;
        assert_eq!(ids.reserve().unwrap().get(), FIRST);
    }

    #[test]
    fn concurrent_reservations_are_distinct_until_drop() {
        let leases: Vec<_> = std::thread::scope(|scope| {
            let workers: Vec<_> = (0..8).map(|_| scope.spawn(ConnectionId::acquire)).collect();
            workers.into_iter().map(|worker| worker.join().unwrap()).collect()
        });
        let numbers: HashSet<_> = leases.iter().map(ConnectionId::value).collect();
        assert_eq!(numbers.len(), leases.len());
        assert!(numbers.iter().all(|n| (FIRST..=LAST).contains(n)));
        drop(leases);
        let ids = IDS.lock().unwrap();
        assert!(numbers.iter().all(|number| !ids.live.contains_key(number)));
    }

    #[test]
    fn lock_owner_requires_authentication_and_matches_the_connection_incarnation() {
        let mut ids = ConnectionIds {
            next: FIRST,
            next_generation: SessionLockOwner::GENERATION_MASK,
            live: HashMap::new(),
        };
        let reserved = ids.reserve().unwrap();
        let first = SessionLockOwner {
            connection_id: reserved.get(),
            generation: SessionLockOwner::GENERATION_MASK,
        };
        assert!(!ids.owns_lock(first));
        ids.activate(reserved);
        assert!(ids.owns_lock(first));
        ids.live.remove(&reserved.get());
        assert!(!ids.owns_lock(first));

        ids.next = reserved.get();
        let reused = ids.reserve().unwrap();
        ids.activate(reused);
        assert_eq!(reused, reserved);
        assert!(!ids.owns_lock(first));
        assert!(ids.owns_lock(SessionLockOwner { generation: 0, ..first }));
    }
}
