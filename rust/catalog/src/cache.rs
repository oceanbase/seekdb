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
// Two entries per bucket let a name lookup and a procedure lookup survive
// a slot collision without increasing the total payload budget. Keep the
// invalidation slots independent of the bucket layout.
const SLOT_BYTES: usize = 32 * 1024;

pub(crate) trait CacheValue: Clone + Send + Sync + 'static {
    fn heap_bytes(&self) -> usize;
}

impl<T: Record> CacheValue for Option<T> {
    fn heap_bytes(&self) -> usize {
        self.as_ref().map_or(0, Record::heap_bytes)
    }
}

impl CacheValue for Relation {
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

struct Entry {
    tablet: TabletId,
    key: Vec<u8>,
    generation: u64,
    value: std::sync::Arc<dyn std::any::Any + Send + Sync>,
}

#[derive(Default)]
struct Bucket {
    newest: Option<Entry>,
    older: Option<Entry>,
}

impl Bucket {
    fn insert(&mut self, entry: Entry) {
        if !self.newest.as_ref().is_some_and(|old| {
            old.tablet == entry.tablet && old.key == entry.key
        }) {
            self.older = self.newest.take();
        }
        self.newest = Some(entry);
    }
}

/// One bounded set of slots per open store, shared by all connections.
/// Tuple entries include misses. Relation entries pin derived descriptors.
pub struct Cache {
    buckets: Box<[Mutex<Bucket>]>,
}

impl Default for Cache {
    fn default() -> Self {
        Self {
            buckets: (0..CAPACITY / 2).map(|_| Mutex::default()).collect(),
        }
    }
}

impl Cache {
    pub(crate) fn load<T: CacheValue>(
        &self,
        snapshot: &dyn View,
        tablet: TabletId,
        key: &[u8],
        read: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        #[cfg(feature = "catalog-test")]
        if std::env::var_os("SEEKDB_TEST_BYPASS_CACHE").is_some() {
            return read();
        }
        let id = slot(tablet, key);
        let Some(generation) = snapshot.cache_generation(id) else {
            return read();
        };
        let cell = &self.buckets[usize::from(id) % self.buckets.len()];
        {
            let bucket = cell.lock().unwrap();
            for hit in bucket.newest.iter().chain(&bucket.older) {
                if hit.tablet == tablet && hit.key == key && hit.generation == generation {
                    return hit
                        .value
                        .downcast_ref::<T>()
                        .cloned()
                        .ok_or(Error::InvalidCatalog);
                }
            }
        }
        // Never hold the cache mutex during storage access.
        let value = read()?;
        let charge = key.len() + 2 * size_of::<usize>() + size_of::<T>() + value.heap_bytes();
        if charge > SLOT_BYTES {
            return Ok(value);
        }
        let mut guard = cell.lock().unwrap();
        if snapshot.cache_generation(id) == Some(generation) {
            guard.insert(Entry {
                tablet,
                key: key.to_vec(),
                generation,
                value: std::sync::Arc::new(value.clone()),
            });
        }
        Ok(value)
    }

    pub(super) fn reader<'a>(
        &'a self,
        catalog: DatabaseCatalog<'a>,
        snapshot: &'a dyn View,
    ) -> Reader<'a> {
        let mut reader = catalog.local(snapshot);
        if !snapshot.has_transaction_writes() {
            reader.cache = Some(self);
        }
        reader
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
    let index = GLOBAL.root(Oid(2671));
    let name = "new_db";
    let key = name.as_bytes();

    // Interleave the commit and second lookup after the first read but
    // before it returns its result to the cache. No scheduling assumptions.
    let old = cache
        .load(&before, index, key, || {
            let missing = catalog.shared(&before).lookup::<Database>(Oid(2671), key)?;
            let tx = engine.begin(engine::Isolation::ReadCommitted, false).map_err(error::Error::from)?;
            catalog.edit(&engine.catalog_transaction(&tx), &before).stage_create_database(name)?;
            engine.commit(&tx).map_err(error::Error::from)?;
            let current = engine.snapshot(None).map_err(error::Error::from)?;
            let found = cache.load(&current, index, key, || {
                catalog.shared(&current).lookup::<Database>(Oid(2671), key)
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
fn oversized_records_bypass_admission() {
    let tmp = tempfile::tempdir().unwrap();
    let store = crate::races::store(tmp.path());
    let cache = Cache::default();
    let snapshot = store.snapshot(None).unwrap();
    let root = GLOBAL.root(Oid(2671));
    let key = b"large";
    let large = cache
        .load(&snapshot, root, key, || {
            Ok(Some(Database {
                oid: Oid(42),
                datname: "a".repeat(SLOT_BYTES),
                datdba: Oid(10),
                datallowconn: 1,
            }))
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
    let mut collisions = (6..100_000)
        .map(|db| DatabaseId(db).root(Class::DEF.oid))
        .filter(|tablet| slot(*tablet, &first) == slot(local, &first));
    let other = collisions.next().unwrap();
    let third = collisions.next().unwrap();
    let present = Some(Database {
        oid: Oid(5),
        datname: "local".into(),
        datdba: Oid(10),
        datallowconn: 1,
    });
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
    let retained: Option<Database> = cache
        .load(&snapshot, local, &first, || panic!("colliding lookups evicted each other"))
        .unwrap();
    assert_eq!(retained, present);
    // Insertion of a third key must evict the oldest fill, even across databases.
    let missing: Option<Database> = cache.load(&snapshot, third, &first, || Ok(None)).unwrap();
    assert_eq!(missing, absent);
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
