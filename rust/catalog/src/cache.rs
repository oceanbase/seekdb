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

use super::*;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::Mutex;

const CAPACITY: usize = 2048;
// Wide descriptors can borrow unused space from nearby slots. Keep the
// same total payload bound without a global lock or counter.
const SLOT_BYTES: usize = 32 * 1024;
const GROUP_SLOTS: usize = 8;
const GROUP_BYTES: usize = GROUP_SLOTS * SLOT_BYTES;

pub(crate) trait CacheValue: Clone + Send + Sync + 'static {
    const MAX_BYTES: usize = SLOT_BYTES;

    fn position(slot: u16) -> usize {
        usize::from(slot)
    }

    fn heap_bytes(&self) -> usize;
}

impl<T: Record> CacheValue for Option<T> {
    fn heap_bytes(&self) -> usize {
        self.as_ref().map_or(0, Record::heap_bytes)
    }
}

impl CacheValue for Relation {
    const MAX_BYTES: usize = GROUP_BYTES / 2;

    // A class tuple and its compiled descriptor share one invalidation
    // generation. Place them in opposite halves of the same fixed budget
    // so opening one does not evict the other.
    fn position(slot: u16) -> usize {
        usize::from(slot) ^ (CAPACITY / 2)
    }

    fn heap_bytes(&self) -> usize {
        self.retained_bytes()
    }
}

impl CacheValue for ::sql_types::SqlType {
    fn heap_bytes(&self) -> usize {
        // Only named enums are cached by catalog index prefix.
        self.named_enum_heap_bytes().unwrap_or(SLOT_BYTES)
    }
}

// A collision can evict or invalidate an unrelated entry. Lookups always
// compare the complete key, including the database-scoped tablet.
pub(crate) fn slot(tablet: TabletId, key: &[u8]) -> u16 {
    slot_hash(tablet, invalidation_key(tablet, key))
}

// Attribute DDL changes two keys per column. Group their invalidations
// by relation so creating a wide table does not evict unrelated builtins.
// Primary keys pack attnum into the low 16 bits. The name index starts
// with the complete attrelid. Cache entries still use the full key.
fn invalidation_key(tablet: TabletId, key: &[u8]) -> &[u8] {
    let prefix = match Oid(tablet.0 as u32) {
        oid if oid == Attribute::DEF.oid => size_of::<i64>() - size_of::<i16>(),
        Attribute::NAME_INDEX => size_of::<i64>(),
        _ => return key,
    };
    key.get(..prefix).unwrap_or(key)
}

fn slot_hash(tablet: TabletId, key: &[u8]) -> u16 {
    let mut h = DefaultHasher::new();
    (tablet.0, key).hash(&mut h);
    (h.finish() % CAPACITY as u64) as u16
}

type SharedValue = std::sync::Arc<dyn std::any::Any + Send + Sync>;

struct Entry {
    charge: usize,
    tablet: TabletId,
    key: Vec<u8>,
    generation: u64,
    value: SharedValue,
}

#[derive(Default)]
struct Group {
    slots: [Option<Entry>; GROUP_SLOTS],
    bytes: usize,
}

/// One bounded set of slots per open store, shared by all connections.
/// Tuple entries include misses. Relation entries pin derived descriptors.
pub struct Cache {
    groups: Box<[Mutex<Group>]>,
}

impl Default for Cache {
    fn default() -> Self {
        Self {
            groups: (0..CAPACITY / GROUP_SLOTS)
                .map(|_| Mutex::default())
                .collect(),
        }
    }
}

// The lookup and a possible fill use the same slot and snapshot generation.
// This handle never holds a lock while the caller reads storage.
struct CacheSlot<'a> {
    group: &'a Mutex<Group>,
    snapshot: &'a dyn View,
    offset: usize,
    id: u16,
    generation: u64,
    tablet: TabletId,
    key: &'a [u8],
}

impl CacheSlot<'_> {
    fn hit<T: CacheValue>(&self) -> Result<Option<T>> {
        let group = self.group.lock().unwrap();
        group.slots[self.offset].as_ref()
            .filter(|hit| hit.tablet == self.tablet && hit.key == self.key && hit.generation == self.generation)
            .map(|hit| hit.value.downcast_ref::<T>().cloned().ok_or(Error::InvalidCatalog))
            .transpose()
    }

    fn fill(&self, payload: usize, limit: usize, copy: &dyn Fn() -> SharedValue) {
        let charge = self.key.len() + 2 * size_of::<usize>() + payload;
        if charge > limit {
            return;
        }
        let mut group = self.group.lock().unwrap();
        let retained = group.bytes - group.slots[self.offset].as_ref().map_or(0, |old| old.charge);
        if charge > GROUP_BYTES - retained || self.snapshot.cache_generation(self.id) != Some(self.generation) {
            return;
        }
        group.slots[self.offset] = Some(Entry {
            charge,
            tablet: self.tablet,
            key: self.key.to_vec(),
            generation: self.generation,
            value: copy(),
        });
        group.bytes = retained + charge;
    }
}

impl Cache {
    fn locate<'a>(
        &'a self, snapshot: &'a dyn View, tablet: TabletId, key: &'a [u8],
        position: fn(u16) -> usize,
    ) -> Option<CacheSlot<'a>> {
        #[cfg(feature = "catalog-test")]
        if std::env::var_os("SEEKDB_TEST_BYPASS_CACHE").is_some() {
            return None;
        }
        let prefix = invalidation_key(tablet, key);
        let id = slot_hash(tablet, prefix);
        let generation = snapshot.cache_generation(id)?;
        let position = position(if prefix.len() == key.len() { id } else { slot_hash(tablet, key) });
        Some(CacheSlot {
            group: &self.groups[position / GROUP_SLOTS],
            snapshot,
            offset: position % GROUP_SLOTS,
            id,
            generation,
            tablet,
            key,
        })
    }

    pub(crate) fn lookup<T: CacheValue>(
        &self, snapshot: &dyn View, tablet: TabletId, key: &[u8],
    ) -> Result<Option<T>> {
        match self.locate(snapshot, tablet, key, T::position) {
            Some(slot) => slot.hit(),
            None => Ok(None),
        }
    }

    pub(crate) fn load<T: CacheValue>(
        &self,
        snapshot: &dyn View,
        tablet: TabletId,
        key: &[u8],
        read: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        let Some(slot) = self.locate(snapshot, tablet, key, T::position) else {
            return read();
        };
        if let Some(hit) = slot.hit()? {
            return Ok(hit);
        }
        let value = read()?;
        let payload = size_of::<T>() + value.heap_bytes();
        slot.fill(payload, T::MAX_BYTES, &|| std::sync::Arc::new(value.clone()));
        Ok(value)
    }
}
