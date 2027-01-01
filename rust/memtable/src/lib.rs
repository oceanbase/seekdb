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

//! Physical tablet generations. Only the active index accepts reservations.
//! The caller serializes view changes with snapshot and WAL cut selection.
use smallvec::{smallvec, SmallVec};
use std::{
    cell::OnceCell,
    collections::{btree_map::Entry, BTreeMap, BinaryHeap},
    ops::{Bound, RangeBounds},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Condvar, LockResult, Mutex, OnceLock, RwLock, RwLockReadGuard, RwLockWriteGuard,
        TryLockError,
    },
};

type Slot<C> = (Arc<[u8]>, C);

#[derive(Default)]
pub struct MemTable<C> {
    rows: RwLock<Rows<C>>,
    // A sealed partition can only lose keys. Appends beyond its high key
    // need neither the partition latch nor a lookup in the older index.
    sealed_last: OnceLock<Arc<[u8]>>,
    writers: AtomicUsize,
    exports: AtomicUsize,
    reclaimers: AtomicUsize,
    retired: OnceLock<RetiredBytes>,
    drains: AtomicUsize,
    changed: Condvar,
    wait: Mutex<()>,
    retries: [Mutex<()>; 4],
    spinning_writers: AtomicUsize,
    split_requested: AtomicBool,
}

// A retired partition can still belong to an in-flight writer's older view.
// Drop the charge after the partition's rows, including on the last reader.
struct RetiredBytes {
    counter: Arc<AtomicUsize>,
    bytes: usize,
}

impl Drop for RetiredBytes {
    fn drop(&mut self) {
        self.counter.fetch_sub(self.bytes, Ordering::Relaxed);
    }
}

/// Only a borrow of the tablet's current generation can reserve new keys.
/// Rotation requires exclusive access to the tablet.
pub struct ActiveRows<'a, C> {
    generation: &'a Generation<C>,
    parts: SmallVec<[RwLockWriteGuard<'a, Rows<C>>; 1]>,
}

impl<C: Default + Clone> ActiveRows<'_, C> {
    pub fn reserve_prepared(&mut self, key: Arc<[u8]>, candidate: C) -> (C, bool) {
        self.parts[self.generation.position(&key)].insert_or_get(key, || candidate)
    }

    pub fn reserve(&mut self, key: &[u8], likely_new: bool) -> (C, bool) {
        self.parts[self.generation.position(key)].reserve(key, likely_new)
    }

    pub fn get(&self, key: &[u8]) -> Option<&C> {
        self.parts[self.generation.position(key)].get(key)
    }

    pub fn remove(&mut self, key: &[u8]) -> Slot<C> {
        self.parts[self.generation.position(key)].remove(key)
    }
}

/// A failed attempt identifies the index to wait on after releasing state.
pub type Admission<C, T> = Result<T, Arc<MemTable<C>>>;

/// Only one contender requests exclusive transaction state. A drain,
/// export or reclaim pass can still prevent the split before installation.
/// Dropping an uninstalled request lets a later contention event retry.
pub struct AdmissionUpdate<'a, C> {
    index: &'a Arc<MemTable<C>>,
    installed: bool,
}

impl<C> Drop for AdmissionUpdate<'_, C> {
    fn drop(&mut self) {
        if !self.installed {
            self.index.split_requested.store(false, Ordering::Relaxed);
        }
    }
}

/// Outlives the admission latch until the batch is either installed or cancelled.
pub struct WritePin<C>(Arc<MemTable<C>>);

impl<C> Drop for WritePin<C> {
    fn drop(&mut self) {
        if self.0.writers.fetch_sub(1, Ordering::AcqRel) == 1 && self.0.draining() {
            self.0.notify();
        }
    }
}

/// Close admission while in-flight batches publish or cancel. Acquired under
/// the caller's exclusive state latch. Neither side waits under that latch.
pub struct Drain<C>(Arc<MemTable<C>>);

impl<C> Drain<C> {
    pub fn wait_until(&self, deadline: std::time::Instant) {
        let timeout = deadline.saturating_duration_since(std::time::Instant::now());
        drop(
            self.0
                .changed
                .wait_timeout_while(self.0.wait.lock().unwrap(), timeout, |_| {
                    self.0.writers.load(Ordering::Acquire) != 0
                })
                .unwrap(),
        );
    }
}

impl<C> Drop for Drain<C> {
    fn drop(&mut self) {
        if self.0.drains.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.0.notify();
        }
    }
}

// Bound both sides of a contested index edit. Neither a descheduled writer
// nor a long-lived reader can keep another thread spinning indefinitely.
const INDEX_SPINS: usize = 128;

impl<C> MemTable<C> {
    pub fn read(&self) -> LockResult<RwLockReadGuard<'_, Rows<C>>> {
        // try_write does not queue with the lock. Give current readers a
        // chance to leave before new readers enter the same partition.
        for _ in 0..INDEX_SPINS {
            if self.spinning_writers.load(Ordering::Relaxed) == 0 {
                break;
            }
            std::hint::spin_loop();
        }
        self.rows.read()
    }

    /// Transfer an existing charge after removing this partition from the directory.
    pub fn retire_bytes(&self, counter: Arc<AtomicUsize>, bytes: usize) {
        assert!(self.retired.set(RetiredBytes { counter, bytes }).is_ok());
    }

    /// The owner excludes new pins for the duration of reclamation.
    pub fn reclaim(&self) -> RwLockWriteGuard<'_, Rows<C>> {
        let rows = self.rows.write().unwrap();
        assert_eq!(self.exports.load(Ordering::Acquire), 0);
        assert_eq!(self.writers.load(Ordering::Acquire), 0);
        rows
    }

    pub fn draining(&self) -> bool {
        self.drains.load(Ordering::Acquire) != 0
    }

    fn layout_pinned(&self) -> bool {
        self.exports.load(Ordering::Acquire) != 0 || self.reclaimers.load(Ordering::Acquire) != 0
    }

    fn notify(&self) {
        let _guard = self.wait.lock().unwrap();
        self.changed.notify_all();
    }

    fn try_write(&self) -> Option<RwLockWriteGuard<'_, Rows<C>>> {
        // Short index edits often finish before a writer could drop and
        // reacquire its transaction view. Never park under that view.
        let mut result = self.rows.try_write();
        if matches!(result, Err(TryLockError::WouldBlock)) {
            // Only a hint for readers. The RwLock still protects all row data.
            self.spinning_writers.fetch_add(1, Ordering::Relaxed);
            for _ in 0..INDEX_SPINS {
                std::hint::spin_loop();
                result = self.rows.try_write();
                if !matches!(result, Err(TryLockError::WouldBlock)) {
                    break;
                }
            }
            self.spinning_writers.fetch_sub(1, Ordering::Relaxed);
        }
        match result {
            Ok(rows) => Some(rows),
            Err(TryLockError::WouldBlock) => None,
            Err(TryLockError::Poisoned(error)) => panic!("poisoned tablet index: {error}"),
        }
    }

    /// Called after releasing transaction state. Bound the number of
    /// waiters spinning on the index latch. Independent queues let the
    /// next writer make progress while another waiter is descheduled.
    ///
    /// If maintenance is needed, apply the returned operation to the current
    /// tablet under exclusive state. Dropping it allows another writer to retry.
    pub fn wait_for_admission(self: &Arc<Self>, writer: u64) -> Option<AdmissionUpdate<'_, C>> {
        if !self.draining() {
            let queue = &self.retries[writer as usize % self.retries.len()];
            let _turn = queue.lock().unwrap();
            // A drain may have started while we were queued. The caller
            // always revalidates the active generation and write admission.
            if !self.draining() {
                let n = self.rows.write().unwrap().slots.len();
                if n < MIN_SPLIT_SLOTS
                    || self.layout_pinned()
                    || self.split_requested.swap(true, Ordering::Relaxed)
                {
                    return None;
                }
                return Some(AdmissionUpdate {
                    index: self,
                    installed: false,
                });
            }
        }
        drop(
            self.changed
                .wait_while(self.wait.lock().unwrap(), |_| self.draining())
                .unwrap(),
        );
        None
    }
}

// Bound both the work under exclusive transaction state and the number of
// extra indexes. Small or uncontended generations keep a single tree.
const MIN_SPLIT_SLOTS: usize = 2048;
const MAX_MOVED_SLOTS: usize = 4096;
const PARTS: usize = 64;

#[derive(Clone)]
struct Partition<C> {
    lower: Arc<[u8]>,
    index: Arc<MemTable<C>>,
}

#[derive(Clone, Default)]
struct Generation<C> {
    // Admission, pins and the freeze cut belong to the whole generation.
    first: Arc<MemTable<C>>,
    extra: Vec<Partition<C>>,
}

impl<C> Generation<C> {
    fn position(&self, key: &[u8]) -> usize {
        self.extra
            .partition_point(|part| part.lower.as_ref() <= key)
    }

    fn at(&self, i: usize) -> &Arc<MemTable<C>> {
        if i == 0 {
            &self.first
        } else {
            &self.extra[i - 1].index
        }
    }

    fn for_key(&self, key: &[u8]) -> &Arc<MemTable<C>> {
        self.at(self.position(key))
    }

    // A partition includes its lower bound and excludes the next one.
    fn shared_prefix_len(&self, position: usize, keys: &[&[u8]]) -> usize {
        if self.extra.is_empty() || keys.len() == 1 {
            return keys.len();
        }
        let (left, right) = self.extra.split_at(position);
        let lower = left.last().map(|part| part.lower.as_ref());
        let upper = right.first().map(|part| part.lower.as_ref());
        1 + keys[1..]
            .iter()
            .take_while(|&&key| lower.is_none_or(|lo| lo <= key) && upper.is_none_or(|hi| key < hi))
            .count()
    }

    fn parts(&self) -> impl DoubleEndedIterator<Item = &Arc<MemTable<C>>> {
        std::iter::once(&self.first).chain(self.extra.iter().map(|part| &part.index))
    }

    fn is_empty(&self) -> bool {
        self.parts().all(|m| m.read().unwrap().is_empty())
    }
}

/// A rotation seals the generation with its owner's coverage metadata.
/// The index never needs to interpret transaction state or log positions.
#[derive(Default)]
pub struct Tablet<C, Cut> {
    // Oldest prefix. Holds only MVCC identities whose images belong to a
    // published root. Never an insertion target for foreground writers.
    published: Option<Arc<MemTable<C>>>,
    published_last: Vec<u8>,
    frozen: Vec<(Generation<C>, Cut)>,
    active: Generation<C>,
    points: OnceLock<Arc<PointView<C>>>,
}

/// Routing for a single generation. Readers still lock the actual partition
/// and check MVCC. A layout edit retires this view before moving any keys.
pub struct PointView<C> {
    active: Generation<C>,
    stale: AtomicBool,
}

impl<C> PointView<C> {
    /// None asks the caller to retry through the current tablet directory.
    pub fn lookup<T>(&self, key: &[u8], project: impl FnOnce(Option<&C>) -> T) -> Option<T> {
        let rows = self.active.for_key(key).read().unwrap();
        // Check under the partition latch. A split or publication that already
        // moved a key released this same latch after invalidating the view.
        if self.stale.load(Ordering::Acquire) {
            return None;
        }
        Some(project(rows.get(key)))
    }
}

impl<C, Cut> Drop for Tablet<C, Cut> {
    fn drop(&mut self) {
        self.invalidate_points();
    }
}

impl<C, Cut> Tablet<C, Cut> {
    /// A single directory suffices only while there are no older sources.
    pub fn point_view(&self) -> Option<Arc<PointView<C>>>
    where
        C: Clone,
    {
        if self.older().next().is_some() {
            return None;
        }
        Some(Arc::clone(self.points.get_or_init(|| {
            Arc::new(PointView {
                active: self.active.clone(),
                stale: AtomicBool::new(false),
            })
        })))
    }

    fn invalidate_points(&mut self) {
        if let Some(view) = self.points.take() {
            view.stale.store(true, Ordering::Release);
        }
    }

    pub fn draining(&self) -> bool {
        self.active.first.draining()
    }

    pub fn frozen_count(&self) -> usize {
        self.frozen.len()
    }

    fn generations(&self) -> impl DoubleEndedIterator<Item = &Generation<C>> {
        self.frozen.iter().map(|(generation, _)| generation)
    }

    pub fn sources(&self) -> impl DoubleEndedIterator<Item = &Arc<MemTable<C>>> {
        self.older().chain(self.active.parts())
    }

    pub fn older(&self) -> impl DoubleEndedIterator<Item = &Arc<MemTable<C>>> {
        self.published
            .iter()
            .chain(self.generations().flat_map(Generation::parts))
    }

    pub fn older_for<'a, 'k>(
        &'a self,
        key: &'k [u8],
    ) -> impl Iterator<Item = &'a Arc<MemTable<C>>> + use<'a, 'k, C, Cut> {
        self.published
            .iter()
            .filter(move |_| self.published_last.as_slice() >= key)
            .chain(self.generations().map(move |g| g.for_key(key))
                .filter(move |part| part.sealed_last.get().is_none_or(|last| last.as_ref() >= key)))
    }

    /// Pending publication only covers rows exported by freeze(). All
    /// current active slots were reserved after that cut.
    pub fn frozen_rows(&self) -> Read<'_, C> {
        Read::new(self.generations().flat_map(Generation::parts))
    }

    pub fn sources_for<'a, 'k>(
        &'a self,
        key: &'k [u8],
    ) -> impl Iterator<Item = &'a Arc<MemTable<C>>> + use<'a, 'k, C, Cut> {
        self.older_for(key)
            .chain(std::iter::once(self.active.for_key(key)))
    }

    pub fn read_key(&self, key: &[u8]) -> PointRead<'_, C> {
        PointRead::new(self.sources_for(key))
    }

    /// Read the longest consecutive prefix sharing the first key's partition
    /// in every generation. Drop the view before reading the next prefix.
    pub fn read_key_prefix(&self, keys: &[&[u8]]) -> Option<(PointRead<'_, C>, usize)> {
        let first = *keys.first()?;
        let mut len = keys.len();
        let generations = self.generations().chain(std::iter::once(&self.active));
        let parts = generations.map(|generation| {
            let position = generation.position(first);
            // Each generation may have split at different keys.
            len = generation.shared_prefix_len(position, &keys[..len]);
            generation.at(position)
        });
        let read = PointRead::new(self.published.iter().chain(parts));
        Some((read, len))
    }

    pub fn read_active(&self) -> ActiveRead<'_, C> {
        ActiveRead(self.active.parts().map(|m| m.read().unwrap()).collect())
    }

    // Restrict the locks for short scans. The row iterator applies exact
    // inclusivity at either end, including an excluded partition boundary.
    pub fn read_active_range(&self, bounds: (Bound<&[u8]>, Bound<&[u8]>)) -> ActiveRead<'_, C> {
        let start = match bounds.0 {
            Bound::Unbounded => 0,
            Bound::Included(key) | Bound::Excluded(key) => self.active.position(key),
        };
        let end = match bounds.1 {
            Bound::Unbounded => self.active.extra.len(),
            Bound::Included(key) | Bound::Excluded(key) => self.active.position(key),
        };
        ActiveRead(
            (start..=end)
                .map(|i| self.active.at(i).read().unwrap())
                .collect(),
        )
    }

    pub fn drain(&self) -> Option<Drain<C>> {
        if !self.writing() {
            return None;
        }
        self.active.first.drains.fetch_add(1, Ordering::Release);
        Some(Drain(self.active.first.clone()))
    }

    /// Synchronous replay or cleanup under the owner's exclusive latch.
    pub fn write_active(&self) -> ActiveRows<'_, C> {
        ActiveRows {
            generation: &self.active,
            parts: self
                .active
                .parts()
                .map(|m| m.rows.write().unwrap())
                .collect(),
        }
    }

    /// Reserve a sorted batch. On contention no slot is published and the
    /// caller keeps its prepared entries for retry.
    pub fn try_reserve_batch(
        &self,
        prepared: &mut Vec<Slot<C>>,
        mut reserved: impl FnMut(usize, C, bool),
    ) -> Admission<C, WritePin<C>>
    where
        C: Default + Clone,
    {
        if self.draining() {
            return Err(self.active.first.clone());
        }
        // Each partition covers one consecutive run. Acquire only those
        // partitions, in key order, before consuming any entries.
        assert!(prepared.is_sorted_by(|a, b| a.0 <= b.0));
        let mut runs = SmallVec::<[_; 1]>::new();
        let mut start = 0;
        while start < prepared.len() {
            let part = self.active.position(&prepared[start].0);
            let index = self.active.at(part);
            let rows = index.try_write().ok_or_else(|| index.clone())?;
            let len = match self.active.extra.get(part) {
                Some(next) => prepared[start..].partition_point(|(key, _)| key < &next.lower),
                None => prepared.len() - start,
            };
            runs.push((len, rows));
            start += len;
        }
        let pin = self.pin_writer();
        let mut entries = prepared.drain(..).enumerate();
        for (len, rows) in &mut runs {
            for (i, (key, candidate)) in entries.by_ref().take(*len) {
                let (value, inserted) = rows.insert_or_get(key, || candidate);
                reserved(i, value, inserted);
            }
        }
        Ok(pin)
    }

    fn pin_writer(&self) -> WritePin<C> {
        self.active.first.writers.fetch_add(1, Ordering::Relaxed);
        WritePin(self.active.first.clone())
    }

    /// Pin the active generation for a write that can use existing chains.
    /// The caller holds admission through this lookup, then serializes the
    /// changes with the row latches. A miss reserves nothing.
    pub fn try_pin_existing<T>(
        &self,
        lookup: impl FnOnce(&dyn Fn(&[u8]) -> Option<C>) -> Option<T>,
    ) -> Option<(T, WritePin<C>)>
    where
        C: Clone,
    {
        if self.draining() {
            return None;
        }
        let chains = lookup(&|key| {
            let rows = self.active.for_key(key).rows.try_read().ok()?;
            let chain = rows.get(key)?.clone();
            rows.writes_since_sample.store(true, Ordering::Relaxed);
            Some(chain)
        })?;
        Some((chains, self.pin_writer()))
    }

    pub fn try_reserve_one(&self, key: &[u8]) -> Admission<C, (C, bool, WritePin<C>)>
    where
        C: Default + Clone,
    {
        if self.draining() {
            return Err(self.active.first.clone());
        }
        // Prepare outside the exclusive latch. Recheck the entry because a
        // concurrent writer can have reserved this key after the lookup.
        let owned = Arc::from(key);
        let candidate = C::default();
        let part = self.active.for_key(key);
        let mut rows = part.try_write().ok_or_else(|| part.clone())?;
        let (chain, inserted) = rows.insert_or_get(owned, || candidate);
        // The caller still holds shared transaction state, so the generation
        // cannot drain or rotate while we pin it. Release the partition before
        // touching counters shared by every partition.
        drop(rows);
        Ok((chain, inserted, self.pin_writer()))
    }

    pub fn writing(&self) -> bool {
        self.active.first.writers.load(Ordering::Acquire) != 0
    }

    pub fn pinned(&self) -> bool {
        self.sources()
            .any(|m| m.exports.load(Ordering::Acquire) != 0)
    }

    /// Remove covered generations without editing their partitions. Active
    /// writers may still consult those partitions via their reserved Arcs.
    pub fn detach_frozen(
        &mut self,
        mut covered: impl FnMut(&Cut) -> bool,
    ) -> Vec<Arc<MemTable<C>>> {
        debug_assert!(!self.pinned());
        self.frozen
            .extract_if(.., |(_, cut)| covered(cut))
            .flat_map(|(g, _)| {
                std::iter::once(g.first).chain(g.extra.into_iter().map(|part| part.index))
            })
            .collect()
    }

    /// Unlink a fully covered prefix without editing chains held by older views.
    pub fn detach_published(&mut self) -> Option<Arc<MemTable<C>>> {
        debug_assert!(!self.pinned());
        self.published_last.clear();
        self.published.take()
    }

    pub fn prune(&mut self) -> bool {
        self.published
            .take_if(|m| m.read().unwrap().is_empty());
        self.frozen.retain(|(m, _)| !m.is_empty());
        self.published.is_none()
            && self.frozen.is_empty()
            && !self.writing()
            && self.active.is_empty()
    }

    pub fn read(&self) -> Read<'_, C> {
        Read::new(self.sources())
    }

    pub fn has_published(&self) -> bool {
        self.published.is_some()
    }

    /// Capture nonempty sources under the owner's exclusive latch. A pass
    /// may pause between batches while writers continue appending rows.
    pub fn reclaim_cursor(&self) -> Option<ReclaimCursor<C>> {
        self.reclaim_sources(true)
    }

    pub fn reclaim_sources(&self, include_published: bool) -> Option<ReclaimCursor<C>> {
        let sources: Vec<_> = self
            .sources()
            .rev()
            .filter(|m| include_published || self.published.as_ref().is_none_or(|p| !Arc::ptr_eq(p, m)))
            .filter(|m| !m.read().unwrap().is_empty())
            .map(|m| {
                m.reclaimers.fetch_add(1, Ordering::Relaxed);
                ReclaimSource(m.clone())
            })
            .collect();
        (!sources.is_empty()).then_some(ReclaimCursor { sources, end: None, before: None })
    }

    pub fn pin(&self) -> Option<Cursor<C>> {
        Cursor::new(self.sources())
    }
}

impl<C: Default, Cut> Tablet<C, Cut> {
    /// An admission waiter can outlive its generation. Revalidate under
    /// the owner's exclusive latch. Cursors retain the original slot layout,
    /// whereas admitted writers retain chains and the generation pin only.
    pub fn apply_admission_update(&mut self, mut request: AdmissionUpdate<'_, C>) {
        let index = request.index;
        if !Arc::ptr_eq(&self.active.first, index)
            || !self.active.extra.is_empty()
            || self.draining()
            || index.layout_pinned()
        {
            return;
        }
        let mut first = index.rows.write().unwrap();
        let n = first.slots.len();
        if n < MIN_SPLIT_SLOTS {
            return;
        }
        self.invalidate_points();
        // Move bounded suffixes in descending key order. With late contention
        // the original index keeps the (possibly large) remaining prefix.
        let step = (n / PARTS).min(MAX_MOVED_SLOTS / (PARTS - 1));
        self.active.extra.reserve_exact(PARTS - 1);
        for _ in 1..PARTS {
            let rows = first.take_suffix(step);
            let lower = rows.by_key.first_key_value().unwrap().0.bytes.clone();
            self.active.extra.push(Partition {
                lower,
                index: Arc::new(MemTable {
                    rows: RwLock::new(rows),
                    split_requested: AtomicBool::new(true),
                    ..Default::default()
                }),
            });
        }
        self.active.extra.reverse();
        if first.slots.len() <= MAX_MOVED_SLOTS {
            first.slots.shrink_to_fit();
        }
        request.installed = true;
    }

    /// Move the oldest contiguous published prefix for one key. Holes must
    /// stay in generation order until the older resident history is gone.
    pub fn publish_prefix(
        &mut self,
        key: PublishedKey,
        mut count: usize,
        mut first: impl FnMut(C) -> C,
        mut join: impl FnMut(&mut C, C),
    ) -> usize
    where
        C: Clone,
    {
        debug_assert!(!self.pinned() && !self.writing());
        self.invalidate_points();
        let mut published = self
            .published
            .get_or_insert_with(Default::default)
            .rows
            .write()
            .unwrap();
        // Deletions can leave a conservative high fence. New publications
        // advance it before readers can observe the corresponding keys.
        if self.published_last.as_slice() < key.as_ref() {
            self.published_last.clear();
            self.published_last.extend_from_slice(&key);
        }
        let mut entry = published.published.entry(key);
        let new_key = matches!(entry, Entry::Vacant(_));
        let mut removed = 0;
        for generation in self
            .frozen
            .iter()
            .map(|(g, _)| g)
            .chain(std::iter::once(&self.active))
        {
            let key = entry.key().as_ref();
            let m = generation.for_key(key);
            if count == 0 {
                break;
            }
            if m.sealed_last.get().is_some_and(|last| last.as_ref() < key) { continue; }
            let mut rows = m.rows.write().unwrap();
            if let Some(slot) = rows.by_key.remove(key) {
                let source = rows.remove_slot(slot).1;
                match entry {
                    Entry::Occupied(ref mut occupied) => join(occupied.get_mut(), source),
                    Entry::Vacant(vacant) => entry = Entry::Occupied(vacant.insert_entry(first(source))),
                }
                count -= 1;
                removed += 1;
            }
        }
        debug_assert_eq!(count, 0);
        removed - usize::from(new_key)
    }

    /// Only consume owner metadata when rotation actually takes place.
    pub fn freeze(&mut self, cut: impl FnOnce() -> Cut) -> Result<Option<Cursor<C>>, Busy> {
        if self.writing() {
            return Err(Busy);
        }
        if !self.active.is_empty() {
            self.invalidate_points();
            for part in self.active.parts() {
                if let Some(last) = part.read().unwrap().last_key() {
                    let _ = part.sealed_last.set(Arc::from(last));
                }
            }
            self.frozen.push((std::mem::take(&mut self.active), cut()));
        }
        // Published-only keys cannot produce a new image. Preserve the
        // older chain for keys with a newer mutation (notably deltas).
        let mut cursor = Cursor::new(self.generations().flat_map(Generation::parts));
        if let (Some(cursor), Some(prefix)) = (&mut cursor, &self.published) {
            prefix.exports.fetch_add(1, Ordering::Relaxed);
            cursor.prefix = Some(Arc::clone(prefix));
        }
        Ok(cursor)
    }
}

#[derive(Debug)]
pub struct Busy;

type ReadGuards<'a, C> = SmallVec<[RwLockReadGuard<'a, Rows<C>>; 1]>;
pub struct Read<'a, C>(ReadGuards<'a, C>);

/// A disjoint generation can be walked in order without merging histories.
pub struct ActiveRead<'a, C>(ReadGuards<'a, C>);

impl<C> ActiveRead<'_, C> {
    pub fn slot_count(&self) -> usize {
        self.0.iter().map(|part| part.slots.len()).sum()
    }

    pub fn slots(&self) -> impl Iterator<Item = &Slot<C>> {
        self.0.iter().flat_map(|part| &part.slots)
    }

    pub fn slot(&self, mut i: usize) -> &Slot<C> {
        for part in &self.0 {
            if let Some(slot) = part.slots.get(i) {
                return slot;
            }
            i -= part.slots.len();
        }
        panic!("slot out of range")
    }

    pub fn range<'b>(
        &'b self,
        bounds: (Bound<&'b [u8]>, Bound<&'b [u8]>),
    ) -> impl DoubleEndedIterator<Item = (&'b [u8], &'b C)> {
        self.0.iter().flat_map(move |part| part.range(bounds))
    }
}

pub type Chains<'a, C> = SmallVec<[&'a C; 2]>;

/// The owner holds the directory stable throughout a point read. A frozen
/// partition can only be finishing an unlink, which needs no other latch.
/// Keep the active reservation barrier, then pin older indexes on first use.
pub struct PointRead<'a, C>(SmallVec<[PointSource<'a, C>; 2]>);

struct PointSource<'a, C> {
    index: &'a MemTable<C>,
    guard: OnceCell<RwLockReadGuard<'a, Rows<C>>>,
}

impl<C> PointSource<'_, C> {
    fn rows(&self) -> &Rows<C> {
        self.guard.get_or_init(|| self.index.read().unwrap())
    }
}

impl<'a, C> PointRead<'a, C> {
    fn new(sources: impl Iterator<Item = &'a Arc<MemTable<C>>>) -> Self {
        let read = Self(
            sources
                .map(|index| PointSource {
                    index,
                    guard: OnceCell::new(),
                })
                .collect(),
        );
        read.0.last().expect("active partition").rows();
        read
    }

    pub fn lookup<'b>(&'b self, key: &'b [u8]) -> impl Iterator<Item = &'b C> + use<'a, 'b, C> {
        self.0
            .iter()
            .rev()
            .filter_map(move |source| source.rows().get(key))
    }

    pub fn ordered_lookups(&self) -> Vec<OrderedLookup<'_, 'a, C>> {
        self.0
            .iter()
            .rev()
            .map(|source| OrderedLookup {
                source,
                entries: None,
            })
            .collect()
    }
}

type Entries<'a> = std::iter::Peekable<std::collections::btree_map::Range<'a, IndexKey, usize>>;

/// A batch of nondecreasing keys can reuse the current B-tree position.
/// Seek on the first probe reaching this generation, or across a large gap.
pub struct OrderedLookup<'a, 'table, C> {
    source: &'a PointSource<'table, C>,
    entries: Option<Entries<'a>>,
}

impl<'a, C> OrderedLookup<'a, '_, C> {
    pub fn probe(&mut self, key: &[u8]) -> Option<&'a C> {
        let rows = self.source.rows();
        if !rows.published.is_empty() { return rows.get(key); }
        let seek = || {
            rows.by_key
                .range::<[u8], _>((Bound::Included(key), Bound::Unbounded))
                .peekable()
        };
        let entries = self.entries.get_or_insert_with(seek);
        for _ in 0..4 {
            let &(next, &slot) = entries.peek()?;
            match next.bytes.as_ref().cmp(key) {
                std::cmp::Ordering::Equal => return Some(&rows.slots[slot].1),
                std::cmp::Ordering::Greater => return None,
                std::cmp::Ordering::Less => {
                    entries.next();
                }
            }
        }
        *entries = seek();
        let &(next, &slot) = entries.peek()?;
        (next.bytes.as_ref() == key).then(|| &rows.slots[slot].1)
    }
}

// One lookahead per source. On equal keys visit older sources first in
// either direction, so callers can always walk a history newest first.
#[derive(PartialEq, Eq)]
struct Head<'a> {
    key: &'a [u8],
    source: usize,
    reverse: bool,
}

impl Ord for Head<'_> {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        if self.reverse != other.reverse {
            return self.reverse.cmp(&other.reverse);
        }
        let order = self.key.cmp(other.key);
        (if self.reverse { order } else { order.reverse() })
            .then_with(|| other.source.cmp(&self.source))
    }
}

impl PartialOrd for Head<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl<'a, C> Read<'a, C> {
    fn new(sources: impl Iterator<Item = &'a Arc<MemTable<C>>>) -> Self {
        Self(sources.map(|m| m.read().unwrap()).collect())
    }

    pub fn lookup<'b>(&'b self, key: &'b [u8]) -> impl Iterator<Item = &'b C> + use<'a, 'b, C> {
        self.0.iter().rev().filter_map(move |r| r.get(key))
    }

    /// Emit equal keys once. Their chains always run oldest to newest, including
    /// in reverse scans. Memory is proportional to source count, independent of limit.
    pub fn range<'b>(
        &'b self,
        bounds: (Bound<&'b [u8]>, Bound<&'b [u8]>),
        reverse: bool,
    ) -> impl Iterator<Item = (&'b [u8], Chains<'b, C>)> + use<'a, 'b, C> {
        let mut inputs: SmallVec<[_; 1]> = self
            .0
            .iter()
            .map(|rows| {
                let mut iter = rows.range(bounds);
                std::iter::from_fn(move || {
                    if reverse {
                        iter.next_back()
                    } else {
                        iter.next()
                    }
                })
                .peekable()
            })
            .collect();
        let mut heads = BinaryHeap::new();
        if inputs.len() > 1 {
            for (source, iter) in inputs.iter_mut().enumerate() {
                if let Some(&(key, _)) = iter.peek() {
                    heads.push(Head {
                        key,
                        source,
                        reverse,
                    });
                }
            }
        }
        // Keep the leading source outside the heap. The heap root is the
        // next competitor, unchanged until a different source takes the lead.
        let mut leader = heads.pop();
        std::iter::from_fn(move || {
            if let [single] = inputs.as_mut_slice() {
                return single.next().map(|(k, c)| (k, smallvec![c]));
            }
            let key = leader.as_ref()?.key;
            let mut chains = Chains::new();
            while let Some(head) = leader.as_mut() {
                if head.key != key {
                    break;
                }
                let iter = &mut inputs[head.source];
                chains.push(iter.next().unwrap().1);
                if let Some(&(next, _)) = iter.peek() {
                    head.key = next;
                    let Some(mut other) = heads.peek_mut() else {
                        break;
                    };
                    if *head > *other {
                        break;
                    }
                    std::mem::swap(head, &mut *other);
                } else {
                    leader = heads.pop();
                }
            }
            Some((key, chains))
        })
    }
}

// Only an export excludes reclamation. Both exports and unfinished
// reclamation exclude repartitioning the index they are walking.
struct ReclaimSource<C>(Arc<MemTable<C>>);

impl<C> Drop for ReclaimSource<C> {
    fn drop(&mut self) {
        self.0.reclaimers.fetch_sub(1, Ordering::Release);
    }
}

pub struct ReclaimCursor<C> {
    sources: Vec<ReclaimSource<C>>,
    end: Option<usize>,
    before: Option<Box<[u8]>>,
}

impl<C> ReclaimCursor<C> {
    pub fn is_done(&self) -> bool {
        self.sources.is_empty()
    }

    /// The visitor returns work charged and whether to detach the entry.
    /// Traverse backwards so swap_remove only moves already processed rows
    /// or new appends. Neither belongs to the remaining prefix.
    pub fn visit<'a>(
        &mut self,
        batch: &'a mut ReclaimBatch<C>,
        budget: std::num::NonZeroUsize,
        mut visit: impl FnMut(&[u8], &mut C) -> (usize, bool),
    ) -> ReclaimGuard<'a, C> {
        let source = self.sources.last().expect("reclaim cursor exhausted");
        let index = batch.source.insert(Arc::clone(&source.0));
        let mut rows = index.reclaim();
        let mut empty = Vec::new();
        let mut remaining = budget.get();
        if !rows.published.is_empty() {
            let before = self.before.take();
            let end = before.as_deref().map_or(Bound::Unbounded, Bound::Excluded);
            let mut keys = rows.published.range_mut::<[u8], _>((Bound::Unbounded, end)).rev().peekable();
            let mut removed = Vec::new();
            while let Some((key, chain)) = keys.next() {
                let (work, remove) = visit(key, chain);
                if remove { removed.push(key.clone()); }
                remaining = remaining.saturating_sub(work.max(1));
                if remaining == 0 {
                    if keys.peek().is_some() { self.before = Some(key[..].into()); }
                    break;
                }
            }
            if self.before.is_none() { self.sources.pop(); }
            for key in removed {
                batch.published.push(rows.published.remove_entry(&key).unwrap());
            }
            batch.emptied = rows.published.is_empty();
            return ReclaimGuard { rows, empty, detached: &mut batch.detached };
        }
        let len = rows.slots.len();
        let mut end = self.end.unwrap_or(len).min(len);
        while end > 0 && remaining > 0 {
            end -= 1;
            let (key, chain) = &mut rows.slots[end];
            let (work, remove) = visit(key, chain);
            remaining = remaining.saturating_sub(work.max(1));
            if remove {
                empty.push(end);
            }
        }
        if end == 0 {
            self.sources.pop();
            self.end = None;
        } else {
            self.end = Some(end);
        }
        batch.emptied = empty.len() == len;
        ReclaimGuard {
            rows,
            empty,
            detached: &mut batch.detached,
        }
    }
}

/// Keeps the index alive across publication. Removed entries are destroyed
/// with the batch, outside both the owner's latch and the index latch.
#[derive(Default)]
pub struct ReclaimBatch<C> {
    source: Option<Arc<MemTable<C>>>,
    published: Vec<(PublishedKey, C)>,
    detached: Vec<Slot<C>>,
    emptied: bool,
}

impl<C> ReclaimBatch<C> {
    pub fn emptied(&self) -> bool {
        self.emptied
    }
}

/// Hold through publication. Releasing the guard unlinks the selected slots
/// before another writer can reserve them.
#[must_use]
pub struct ReclaimGuard<'a, C> {
    rows: RwLockWriteGuard<'a, Rows<C>>,
    empty: Vec<usize>,
    detached: &'a mut Vec<Slot<C>>,
}

impl<C> Drop for ReclaimGuard<'_, C> {
    fn drop(&mut self) {
        self.detached.reserve(self.empty.len());
        for &slot in &self.empty {
            let removed = self.rows.remove_slot(slot);
            self.rows.by_key.remove(removed.0.as_ref());
            self.detached.push(removed);
        }
    }
}

pub struct Cursor<C> {
    prefix: Option<Arc<MemTable<C>>>,
    sources: Vec<Arc<MemTable<C>>>,
    last: Arc<[u8]>,
    next: Option<Arc<[u8]>>,
}

impl<C> Drop for Cursor<C> {
    fn drop(&mut self) {
        for table in self.prefix.iter().chain(&self.sources) {
            table.exports.fetch_sub(1, Ordering::Release);
        }
    }
}

pub type Page<C> = Vec<(Arc<[u8]>, SmallVec<[C; 1]>)>;

impl<C> Cursor<C> {
    fn new<'a>(sources: impl Iterator<Item = &'a Arc<MemTable<C>>>) -> Option<Self>
    where
        C: 'a,
    {
        let sources: Vec<_> = sources.cloned().collect();
        let rows = Read::new(sources.iter());
        let first = rows
            .0
            .iter()
            .filter_map(|r| r.first_key())
            .min()?.into();
        let last = rows.0.iter().filter_map(|r| r.last_key()).max()?.into();
        for m in &sources {
            m.exports.fetch_add(1, Ordering::Relaxed);
        }
        drop(rows);
        Some(Self {
            prefix: None,
            sources,
            last,
            next: Some(first),
        })
    }

    pub fn page(&mut self, max_keys: usize) -> Option<Page<C>>
    where
        C: Clone,
    {
        assert!(max_keys > 0);
        let start = self.next.take()?;
        let prefix = self.prefix.as_ref().map(|table| table.read().unwrap());
        let rows = Read::new(self.sources.iter());
        let mut keys = rows.range(
            (Bound::Included(&start), Bound::Included(&self.last)),
            false,
        );
        let batch = keys
            .by_ref()
            .take(max_keys)
            .map(|(k, c)| {
                let older = prefix.as_ref().and_then(|rows| rows.get(k));
                (Arc::from(k), older.into_iter().chain(c).cloned().collect())
            })
            .collect();
        self.next = keys.next().map(|(key, _)| Arc::from(key));
        Some(batch)
    }
}
// Keep common encoded integer keys inside the tree node. The indirect
// long form keeps the key slot at two words on 64-bit hosts.
const INLINE_KEY_BYTES: usize = 14;

#[derive(Clone, Eq, PartialEq)]
pub struct PublishedKey(KeyBytes);

#[derive(Clone, Eq, PartialEq)]
enum KeyBytes {
    Short { len: u8, bytes: [u8; INLINE_KEY_BYTES] },
    Long(Box<Box<[u8]>>),
}

impl From<&[u8]> for PublishedKey {
    fn from(key: &[u8]) -> Self {
        let mut bytes = [0; INLINE_KEY_BYTES];
        if key.len() > bytes.len() {
            return Self(KeyBytes::Long(Box::new(key.into())));
        }
        bytes[..key.len()].copy_from_slice(key);
        Self(KeyBytes::Short { len: key.len() as u8, bytes })
    }
}

impl std::ops::Deref for PublishedKey {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        match &self.0 {
            KeyBytes::Short { len, bytes } => &bytes[..*len as usize],
            KeyBytes::Long(bytes) => bytes,
        }
    }
}

impl std::borrow::Borrow<[u8]> for PublishedKey {
    fn borrow(&self) -> &[u8] { self }
}

impl Ord for PublishedKey {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering { self[..].cmp(other) }
}

impl PartialOrd for PublishedKey {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> { Some(self.cmp(other)) }
}

#[derive(Eq, PartialEq, Ord, PartialOrd)]
struct IndexKey {
    // Big-endian zero padding preserves byte order. Equal prefixes, including
    // different-length keys ending in zeros, compare by the full slice.
    prefix: u64,
    bytes: Arc<[u8]>,
}

impl IndexKey {
    fn new(key: Arc<[u8]>) -> Self {
        let mut head = [0; 8];
        let n = key.len().min(head.len());
        head[..n].copy_from_slice(&key[..n]);
        Self {
            prefix: u64::from_be_bytes(head),
            bytes: key,
        }
    }
}

impl std::borrow::Borrow<[u8]> for IndexKey {
    fn borrow(&self) -> &[u8] {
        &self.bytes
    }
}

/// Slot numbers are stable until removal. Keys and slot numbers always move together.
/// Keep mutable index metadata off the cache line polled by competing writers.
#[derive(Default)]
#[repr(align(64))]
pub struct Rows<C> {
    writes_since_sample: AtomicBool,
    // Published histories no longer need stable reservation slots or
    // independently owned keys. Only the published partition uses this map.
    published: BTreeMap<PublishedKey, C>,
    by_key: BTreeMap<IndexKey, usize>,
    slots: Vec<Slot<C>>,
}

impl<C> Rows<C> {
    /// Per-row entries in both indexes, excluding their shared key and chain allocations.
    pub const ENTRY_BYTES: usize = size_of::<(IndexKey, usize)>() + size_of::<Slot<C>>();

    pub fn published_entry_bytes(key: &[u8]) -> usize {
        size_of::<(PublishedKey, C)>() + if key.len() <= INLINE_KEY_BYTES { 0 } else { size_of::<Box<[u8]>>() + key.len() }
    }

    fn is_empty(&self) -> bool { self.slots.is_empty() && self.published.is_empty() }

    fn first_key(&self) -> Option<&[u8]> {
        self.by_key.first_key_value().map(|(k, _)| k.bytes.as_ref())
            .or_else(|| self.published.first_key_value().map(|(k, _)| k.as_ref()))
    }

    pub fn slots(&self) -> &[Slot<C>] {
        &self.slots
    }
    pub fn take_activity(&self) -> bool {
        self.writes_since_sample.swap(false, Ordering::Relaxed)
    }
    pub fn last_key(&self) -> Option<&[u8]> {
        self.by_key.last_key_value().map(|(k, _)| k.bytes.as_ref())
            .or_else(|| self.published.last_key_value().map(|(k, _)| k.as_ref()))
    }
    pub fn get(&self, key: &[u8]) -> Option<&C> {
        if self.last_key()? < key { return None; }
        if !self.published.is_empty() { return self.published.get(key); }
        Some(&self.slots[*self.by_key.get(key)?].1)
    }

    /// Return the chain and whether the reservation also owns a new key.
    fn reserve(&mut self, key: &[u8], likely_new: bool) -> (C, bool)
    where
        C: Default + Clone,
    {
        if !likely_new {
            *self.writes_since_sample.get_mut() = true;
            if let Some(chain) = self.get(key) {
                return (chain.clone(), false);
            }
        }
        self.insert_or_get(Arc::from(key), C::default)
    }

    fn insert_or_get(&mut self, key: Arc<[u8]>, make_chain: impl FnOnce() -> C) -> (C, bool)
    where
        C: Clone,
    {
        *self.writes_since_sample.get_mut() = true;
        match self.by_key.entry(IndexKey::new(key)) {
            Entry::Occupied(slot) => (self.slots[*slot.get()].1.clone(), false),
            Entry::Vacant(entry) => {
                let chain = make_chain();
                self.slots
                    .push((Arc::clone(&entry.key().bytes), chain.clone()));
                entry.insert(self.slots.len() - 1);
                (chain, true)
            }
        }
    }

    pub fn remove(&mut self, key: &[u8]) -> Slot<C> {
        if let Some(chain) = self.published.remove(key) { return (Arc::from(key), chain); }
        let slot = self.by_key.remove(key).unwrap();
        self.remove_slot(slot)
    }

    // Moving a suffix must not resize a large prefix under exclusive state.
    fn take_suffix(&mut self, count: usize) -> Self
    where
        C: Default,
    {
        let mut suffix = Self::default();
        suffix.slots.reserve_exact(count);
        for _ in 0..count {
            let (key, slot) = self.by_key.pop_last().unwrap();
            suffix.by_key.insert(key, suffix.slots.len());
            suffix.slots.push(self.swap_remove_slot(slot));
        }
        *self.writes_since_sample.get_mut() = true;
        *suffix.writes_since_sample.get_mut() = true;
        suffix
    }

    fn swap_remove_slot(&mut self, slot: usize) -> Slot<C> {
        let removed = self.slots.swap_remove(slot);
        if let Some((moved_key, _)) = self.slots.get(slot) {
            *self.by_key.get_mut(moved_key.as_ref()).unwrap() = slot;
        }
        removed
    }

    fn remove_slot(&mut self, slot: usize) -> Slot<C> {
        let removed = self.swap_remove_slot(slot);
        if self.slots.len() >= 16 && self.slots.len() == self.slots.capacity() / 4 {
            self.slots.shrink_to_fit();
        }
        removed
    }

    pub fn range<R: RangeBounds<[u8]>>(
        &self,
        bounds: R,
    ) -> impl DoubleEndedIterator<Item = (&[u8], &C)> {
        let bounds = (bounds.start_bound(), bounds.end_bound());
        self.by_key.range::<[u8], _>(bounds)
            .map(|(key, &slot)| (key.bytes.as_ref(), &self.slots[slot].1))
            .chain(self.published.range::<[u8], _>(bounds).map(|(k, v)| (k.as_ref(), v)))
    }
}
