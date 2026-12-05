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

use std::collections::HashSet;
use std::num::NonZeroU32;
use std::sync::{LazyLock, Mutex};

// Zero means unassigned, one is the fixed bootstrap session, and u32::MAX
// is the invalid-session sentinel in the transaction service.
const FIRST: u32 = 2;
const LAST: u32 = u32::MAX - 1;

struct ConnectionIds {
    next: u32,
    live: HashSet<u32>,
}

impl ConnectionIds {
    fn reserve(&mut self) -> Option<NonZeroU32> {
        // Checking at most one more candidate than the number in use also
        // bounds a failed search when every usable ID is held.
        for _ in 0..=self.live.len().min((LAST - FIRST) as usize) {
            let id = self.next;
            self.next = if id == LAST { FIRST } else { id + 1 };
            if self.live.insert(id) {
                return NonZeroU32::new(id);
            }
        }
        None
    }
}

static IDS: LazyLock<Mutex<ConnectionIds>> = LazyLock::new(|| {
    Mutex::new(ConnectionIds { next: FIRST, live: HashSet::new() })
});

// A reservation crosses the handshake and, on login, moves into the Rust
// connection. Internal engine sessions reserve from the same numeric space.
pub(crate) struct ConnectionId(Option<NonZeroU32>);

impl ConnectionId {
    pub(crate) fn acquire() -> Self {
        Self(IDS.lock().unwrap().reserve())
    }

    pub(crate) fn value(&self) -> u32 {
        self.0.map_or(0, NonZeroU32::get)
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

    #[test]
    fn wrap_skips_reserved_and_live_ids() {
        let mut ids = ConnectionIds { next: LAST, live: HashSet::from([FIRST, FIRST + 1]) };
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
        assert!(IDS.lock().unwrap().live.is_disjoint(&numbers));
    }
}
