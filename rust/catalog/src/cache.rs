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

impl<T: Record> CacheValue for Vec<T> {
    fn heap_bytes(&self) -> usize {
        self.capacity() * size_of::<T>() + self.iter().map(Record::heap_bytes).sum::<usize>()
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
        let id = slot(tablet, key);
        let generation = snapshot.cache_generation(id)?;
        let position = position(id);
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

    #[cfg(any(test, feature = "catalog-test"))]
    pub fn open(
        &self,
        catalog: DatabaseCatalog<'_>,
        snapshot: &dyn View,
        name: TableName<'_>,
    ) -> Result<Option<Relation>> {
        catalog
            .with_cache(self)
            .resolver(snapshot)
            .relation(name)?
            .map(|r| r.open())
            .transpose()
    }
}

#[test]
fn late_negative_lookup_cannot_displace_a_published_database() {
    let dir = tempfile::tempdir().unwrap();
    let store = crate::races::store(dir.path());
    let engine = &store;
    let catalog = ClusterCatalog;
    let cache = Cache::default();
    let before = engine.snapshot(None).unwrap();
    let index = GLOBAL.root(Database::NAME_INDEX);
    let name = "new_db";
    let key = name.as_bytes();

    // Interleave the commit and second lookup after the first read but
    // before it returns its result to the cache. No scheduling assumptions.
    let old = cache
        .load(&before, index, key, || {
            let missing = catalog.shared(&before).database_by_name(name)?;
            let tx = engine.begin(engine::Isolation::ReadCommitted, false).map_err(error::Error::from)?;
            catalog.edit(&engine.catalog_transaction(&tx), &before).stage_create_database(Oid(10), name)?;
            engine.commit(&tx).map_err(error::Error::from)?;
            let current = engine.snapshot(None).map_err(error::Error::from)?;
            let found = cache.load(&current, index, key, || {
                catalog.shared(&current).database_by_name(name)
            })?;
            assert!(matches!(found, Some(db) if db.datname == name));
            Ok(missing)
        })
        .unwrap();
    assert!(old.is_none());

    let current = engine.snapshot(None).unwrap();
    let hit: Option<Database> = cache
        .load(&current, index, key, || panic!("lost the newer cache fill"))
        .unwrap();
    assert!(matches!(hit, Some(db) if db.datname == name));
    assert!(!catalog.database_exists(&before, name).unwrap());
    assert!(catalog.database_exists(&current, name).unwrap());
}

#[test]
fn wide_descriptors_share_a_bounded_budget_and_release_space_on_replacement() {
    #[derive(Clone)]
    struct Descriptor(Vec<u8>);
    impl CacheValue for Descriptor {
        const MAX_BYTES: usize = Relation::MAX_BYTES;

        fn heap_bytes(&self) -> usize {
            self.0.len()
        }
    }

    let tmp = tempfile::tempdir().unwrap();
    let store = crate::races::store(tmp.path());
    let snapshot = store.snapshot(None).unwrap();
    let cache = Cache::default();
    let root = GLOBAL.root(Oid(2671));
    let keys = |id| {
        (0..100_000)
            .map(row_store::key)
            .filter(move |k| slot(root, k) == id)
    };
    let mut first = keys(0);
    let a = first.next().unwrap();
    let b = keys(1).next().unwrap();
    let c = keys(2).next().unwrap();
    let replacement = first.next().unwrap();
    let load = |key: &[u8], size| {
        cache
            .load(&snapshot, root, key, || Ok(Descriptor(vec![0; size])))
            .unwrap()
            .0
            .len()
    };
    let wide = 3 * SLOT_BYTES;
    assert_eq!(load(&a, wide), wide);
    assert_eq!(load(&b, wide), wide);
    assert_eq!(load(&c, wide), wide);
    // Two fit. The third must read again without displacing either hit.
    assert_eq!(load(&a, 0), wide);
    assert_eq!(load(&b, 0), wide);
    assert_eq!(load(&c, wide + 1), wide + 1);
    assert_eq!(load(&replacement, 1), 1);
    assert_eq!(load(&c, wide), wide);
    assert_eq!(load(&c, 0), wide);
    assert_eq!(load(&b, 0), wide);
}

#[test]
fn oversized_records_bypass_admission() {
    let tmp = tempfile::tempdir().unwrap();
    let store = crate::races::store(tmp.path());
    let cache = Cache::default();
    let snapshot = store.snapshot(None).unwrap();
    let root = GLOBAL.root(Database::NAME_INDEX);
    let key = b"large";
    let large = cache
        .load(&snapshot, root, key, || {
            Ok(Some(Database::new(Oid(42), "a".repeat(SLOT_BYTES), Oid(10))))
        })
        .unwrap();
    assert_eq!(large.unwrap().datname.len(), SLOT_BYTES);
    let missing: Option<Database> = cache.load(&snapshot, root, key, || Ok(None)).unwrap();
    assert!(missing.is_none());
    let hit: Option<Database> = cache
        .load(&snapshot, root, key, || {
            panic!("negative record not retained")
        })
        .unwrap();
    assert!(hit.is_none());
}

#[test]
fn colliding_keys_evict_without_cross_database_hits() {
    let tmp = tempfile::tempdir().unwrap();
    let store = crate::races::store(tmp.path());
    let snapshot = store.snapshot(None).unwrap();
    let cache = Cache::default();
    let local = DatabaseId(5).root(Class::DEF.oid);
    let first = row_store::key(16384);
    let other = (6..100_000)
        .map(|db| DatabaseId(db).root(Class::DEF.oid))
        .find(|tablet| slot(*tablet, &first) == slot(local, &first))
        .unwrap();
    let present = Some(Database::new(Oid(5), "local".into(), Oid(10)));
    let absent: Option<Database> = None;
    assert_eq!(
        cache
            .load(&snapshot, local, &first, || Ok(present.clone()))
            .unwrap(),
        present
    );
    assert_eq!(
        cache
            .load(&snapshot, other, &first, || Ok(absent.clone()))
            .unwrap(),
        absent
    );
    let hit: Option<Database> = cache
        .load(&snapshot, other, &first, || panic!("lost miss"))
        .unwrap();
    assert_eq!(hit, absent);
    let mut reloaded = false;
    let value = cache
        .load(&snapshot, local, &first, || {
            reloaded = true;
            Ok(present.clone())
        })
        .unwrap();
    assert!(reloaded);
    assert_eq!(value, present);
}
