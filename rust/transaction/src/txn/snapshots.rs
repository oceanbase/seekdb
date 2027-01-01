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

//! Snapshot admission and retention. A current pin is shared until publication
//! invalidates it under the same guard that advances the visible version.
//! Old snapshots retain only the reservation registry, never the current pins.

use super::{export, SnapshotId, TxId, Result, Publication, TxFailure, xid};
use std::{
    collections::{BTreeMap, btree_map::Entry},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Instant,
};

#[derive(Default)]
pub(crate) struct SnapshotManager {
    pub(crate) held_snapshots: BTreeMap<SnapshotId, u64>,
    pub(crate) retained_history_floor: Option<u64>,
    pub(super) exports: BTreeMap<TxId, Vec<export::Export>>,
    current: [OnceLock<Arc<SnapshotReservation>>; SNAPSHOT_SHARDS],
    reservations: Arc<SnapshotReservations>,
}

impl Publication {
    pub(super) fn current_pin(&self) -> Arc<SnapshotReservation> {
        let views = &self.snapshots;
        let shard = SNAPSHOT_SHARD.with(|shard| *shard);
        Arc::clone(views.current[shard].get_or_init(|| {
            let mut pin = views.reserve(self.latest_version);
            pin.catalog_generation = self.catalog.last_invalidation;
            *pin.current.get_mut() = true;
            Arc::new(pin)
        }))
    }
}

impl SnapshotManager {
    pub(crate) fn durable_read_floor(&self, latest: u64) -> u64 {
        self.held_snapshots
            .values()
            .copied()
            .chain(self.retained_history_floor)
            .fold(latest, u64::min)
    }

    pub(super) fn read_floor(&self, latest: u64) -> u64 {
        let durable = self.durable_read_floor(latest);
        self.oldest().map_or(durable, |live| live.min(durable))
    }

    pub(super) fn current(&self) -> Option<&Arc<SnapshotReservation>> {
        SNAPSHOT_SHARD.with(|shard| self.current[*shard].get())
    }

    pub(super) fn invalidate(&mut self, shard: usize) -> Option<Arc<SnapshotReservation>> {
        let pin = self.current[shard].take()?;
        pin.current.store(false, Ordering::Release);
        Some(pin)
    }

    pub(super) fn reserve(&self, version: u64) -> SnapshotReservation {
        self.reservations.reserve(version)
    }

    pub(super) fn oldest(&self) -> Option<u64> {
        self.reservations.oldest()
    }
}

impl SnapshotReservation {
    pub(super) fn timed(&self, deadline: Instant) -> Arc<Self> {
        Arc::new(self.reservations.reserve_timed(self.version, deadline))
    }

    pub(super) fn promote(&self, deadline: Instant) -> Result<Self> {
        self.reservations
            .reserve_before(self.version, Some(deadline))
    }
}

pub(super) const SNAPSHOT_SHARDS: usize = 16;
static NEXT_SNAPSHOT_SHARD: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    pub(super) static SNAPSHOT_SHARD: usize = NEXT_SNAPSHOT_SHARD.fetch_add(1, Ordering::Relaxed) % SNAPSHOT_SHARDS;
}

#[derive(Default)]
struct SnapshotReservations([SnapshotShard; SNAPSHOT_SHARDS]);

#[derive(Default)]
#[repr(align(64))]
struct SnapshotShard(Mutex<SnapshotPins>);

#[derive(Default)]
struct SnapshotPins {
    live: BTreeMap<u64, usize>,
    timed: BTreeMap<(u64, Instant), usize>,
}

impl SnapshotReservations {
    fn reserve(self: &Arc<Self>, version: u64) -> SnapshotReservation {
        self.reserve_before(version, None)
            .expect("unlimited reservation")
    }

    fn reserve_before(
        self: &Arc<Self>,
        version: u64,
        deadline: Option<Instant>,
    ) -> Result<SnapshotReservation> {
        let shard = SNAPSHOT_SHARD.with(|shard| *shard);
        let mut pins = self.0[shard].0.lock().unwrap();
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            return Err(TxFailure::TimedOut.into());
        }
        *pins.live.entry(version).or_default() += 1;
        Ok(self.reservation(shard, version, None))
    }

    fn reserve_timed(self: &Arc<Self>, version: u64, deadline: Instant) -> SnapshotReservation {
        let shard = SNAPSHOT_SHARD.with(|shard| *shard);
        *self.0[shard]
            .0
            .lock()
            .unwrap()
            .timed
            .entry((version, deadline))
            .or_default() += 1;
        self.reservation(shard, version, Some(deadline))
    }

    fn reservation(
        self: &Arc<Self>,
        shard: usize,
        version: u64,
        deadline: Option<Instant>,
    ) -> SnapshotReservation {
        SnapshotReservation {
            reservations: Arc::clone(self),
            shard,
            version,
            deadline,
            current: AtomicBool::new(false),
            catalog_generation: 0,
            xids: OnceLock::new(),
        }
    }

    fn oldest(&self) -> Option<u64> {
        // Reclamation must see one retention boundary across all shards.
        // Pin and release touch only one shard. This is the only multi-shard
        // operation, and it always takes the locks in array order.
        let mut shards = self.0.each_ref().map(|shard| shard.0.lock().unwrap());
        let now = Instant::now();
        shards
            .iter_mut()
            .filter_map(|pins| {
                while pins
                    .timed
                    .first_key_value()
                    .is_some_and(|(&(_, deadline), _)| deadline <= now)
                {
                    pins.timed.pop_first();
                }
                pins.live.first_key_value()
                    .map(|(&version, _)| version)
                    .into_iter()
                    .chain(
                        pins.timed
                            .first_key_value()
                            .map(|(&(version, _), _)| version),
                    )
                    .min()
            })
            .min()
    }
}

pub(super) struct SnapshotReservation {
    pub(super) xids: OnceLock<Arc<xid::Frontier>>,
    pub(super) current: AtomicBool,
    // Valid only while current is true. Published with the shared pin.
    pub(super) catalog_generation: u64,
    reservations: Arc<SnapshotReservations>,
    shard: usize,
    pub(super) version: u64,
    deadline: Option<Instant>,
}

impl Drop for SnapshotReservation {
    fn drop(&mut self) {
        fn release<K: Ord>(entry: Entry<'_, K, usize>) {
            if let Entry::Occupied(mut pin) = entry {
                *pin.get_mut() -= 1;
                if *pin.get() == 0 {
                    pin.remove();
                }
            }
        }

        let mut pins = self.reservations.0[self.shard].0.lock().unwrap();
        if let Some(deadline) = self.deadline {
            release(pins.timed.entry((self.version, deadline)));
        } else {
            release(pins.live.entry(self.version));
        }
    }
}
