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
use bbtree::{BBTreeMap, InlineKey, InlineWord, WithInlineKey};
use smallvec::{smallvec, SmallVec};
use std::{
    borrow::Borrow,
    collections::BinaryHeap,
    hash::{BuildHasher, BuildHasherDefault, DefaultHasher},
    ops::{Bound, RangeBounds},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Condvar, Mutex, OnceLock, Weak,
    },
};

type Entry<C> = (Arc<[u8]>, C);

#[derive(Clone, Eq, PartialEq, Ord, PartialOrd)]
struct Key(Arc<[u8]>);

impl Borrow<[u8]> for Key {
    fn borrow(&self) -> &[u8] {
        &self.0
    }
}

impl InlineKey for Key {
    fn inline_key_at(&self, offset: usize) -> InlineWord {
        self.0.inline_key_at(offset)
    }
}

/// The owner holds shared transaction state while admitting writers. Removal,
/// rotation and draining require exclusive state. Never take a version-chain
/// lock in a tree callback: a leaf latch can be held until the callback exits.
pub struct MemTable<C> {
    rows: BBTreeMap<Key, C, WithInlineKey>,
    len: AtomicUsize,
    sample: Mutex<Vec<Weak<[u8]>>>,
    writes_since_sample: AtomicBool,
    writers: AtomicUsize,
    exports: AtomicUsize,
    decided_through: OnceLock<u64>,
    drains: AtomicUsize,
    changed: Condvar,
    wait: Mutex<()>,
}

impl<C> Default for MemTable<C> {
    fn default() -> Self {
        Self {
            rows: BBTreeMap::with_strategy(WithInlineKey),
            len: AtomicUsize::new(0),
            sample: Mutex::default(),
            writes_since_sample: AtomicBool::new(false),
            writers: AtomicUsize::new(0),
            exports: AtomicUsize::new(0),
            decided_through: OnceLock::new(),
            drains: AtomicUsize::new(0),
            changed: Condvar::new(),
            wait: Mutex::new(()),
        }
    }
}
pub type Admission<C, T> = Result<T, Arc<MemTable<C>>>;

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

impl<C> MemTable<C> {
    pub const ENTRY_BYTES: usize = size_of::<Entry<C>>();
    pub fn len(&self) -> usize {
        self.len.load(Ordering::Relaxed)
    }
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }
    pub fn take_activity(&self) -> bool {
        self.writes_since_sample.swap(false, Ordering::Relaxed)
    }
    pub fn draining(&self) -> bool {
        self.drains.load(Ordering::Acquire) != 0
    }
    fn notify(&self) {
        let _guard = self.wait.lock().unwrap();
        self.changed.notify_all();
    }
    pub fn wait_for_admission(&self) {
        let _guard = self
            .changed
            .wait_while(self.wait.lock().unwrap(), |_| self.draining())
            .unwrap();
    }
    pub fn remove(&self, key: &[u8]) -> Entry<C> {
        let (key, chain) = self.rows.remove_entry(key).unwrap();
        self.len.fetch_sub(1, Ordering::Relaxed);
        (key.0, chain)
    }
}

// A bounded reservoir replaces physical row numbers for estimates. Entries
// are hints only. A dead key is ignored and no version is kept alive.
const SAMPLE_SIZE: usize = 1024;

fn sample_position(n: usize) -> usize {
    let bits = BuildHasherDefault::<DefaultHasher>::default().hash_one(n);
    ((bits as u128 * n as u128) >> 64) as usize
}

impl<C: Clone> MemTable<C> {
    pub fn get(&self, key: &[u8]) -> Option<C> {
        self.rows.get_cloned(key)
    }
    pub fn range<'a, R: RangeBounds<[u8]> + 'a>(
        &'a self,
        bounds: R,
    ) -> impl DoubleEndedIterator<Item = Entry<C>> + 'a {
        self.rows
            .range_cloned::<[u8], _>(bounds)
            .map(|(key, c)| (key.0, c))
    }
    pub fn sampled(&self) -> impl Iterator<Item = Entry<C>> + '_ {
        // Callers may stop after a short prefix. Draw without replacement
        // so the first inserted keys do not dominate small budgets.
        let mut keys = self.sample_keys();
        std::iter::from_fn(move || {
            while !keys.is_empty() {
                let key = keys.swap_remove(sample_position(keys.len()));
                // A reader may still own a removed key after reinsertion.
                let entry = self.rows.read(key.as_ref(), |stored, value| {
                    Arc::ptr_eq(&key, &stored.0).then(|| value.clone())
                });
                if let Some(Some(value)) = entry {
                    return Some((key, value));
                }
            }
            None
        })
    }
    pub fn sample_keys(&self) -> Vec<Arc<[u8]>> {
        self.sample
            .lock()
            .unwrap()
            .iter()
            .filter_map(Weak::upgrade)
            .collect()
    }
    fn record_key(&self, key: &Arc<[u8]>) {
        let n = self.len.fetch_add(1, Ordering::Relaxed) + 1;
        let pos = if n <= SAMPLE_SIZE {
            n - 1
        } else {
            sample_position(n)
        };
        if pos < SAMPLE_SIZE {
            let mut sample = self.sample.lock().unwrap();
            if sample.len() <= pos {
                sample.resize_with(pos + 1, || Weak::<[u8; 0]>::new());
            }
            sample[pos] = Arc::downgrade(key);
        }
    }
    pub fn reserve_prepared(&self, key: Arc<[u8]>, candidate: C) -> (C, bool) {
        self.writes_since_sample.store(true, Ordering::Relaxed);
        let existing = self
            .rows
            .update_or_insert(Key(key.clone()), candidate.clone(), |_, old, _| old.clone())
            .unwrap_or_else(|_| panic!("cannot allocate MemTable index page"));
        if let Some(chain) = existing {
            (chain, false)
        } else {
            self.record_key(&key);
            (candidate, true)
        }
    }
    pub fn reserve(&self, key: &[u8], likely_new: bool) -> (C, bool)
    where
        C: Default,
    {
        if !likely_new {
            if let Some(chain) = self.get(key) {
                self.writes_since_sample.store(true, Ordering::Relaxed);
                return (chain, false);
            }
        }
        self.reserve_prepared(Arc::from(key), C::default())
    }
}

#[derive(Default)]
pub struct Tablet<C> {
    published: Option<Arc<MemTable<C>>>,
    frozen: Vec<Arc<MemTable<C>>>,
    active: Arc<MemTable<C>>,
}
impl<C> Tablet<C> {
    pub fn draining(&self) -> bool {
        self.active.draining()
    }
    pub fn frozen_count(&self) -> usize {
        self.frozen.len()
    }
    pub fn sources(&self) -> impl DoubleEndedIterator<Item = &Arc<MemTable<C>>> {
        self.older().chain(std::iter::once(&self.active))
    }
    pub fn older(&self) -> impl DoubleEndedIterator<Item = &Arc<MemTable<C>>> {
        self.published.iter().chain(self.frozen.iter())
    }
    pub fn unpublished(&self) -> Read<'_, C> {
        Read::new(self.frozen.iter().chain(std::iter::once(&self.active)))
    }
    pub fn active(&self) -> &MemTable<C> {
        &self.active
    }
    pub fn read(&self) -> Read<'_, C> {
        Read::new(self.sources())
    }
    pub fn try_begin_write(&self) -> Admission<C, (&MemTable<C>, WritePin<C>)> {
        if self.draining() {
            return Err(self.active.clone());
        }
        self.active.writers.fetch_add(1, Ordering::Relaxed);
        Ok((&self.active, WritePin(self.active.clone())))
    }
    pub fn drain(&self) -> Option<Drain<C>> {
        if !self.writing() {
            return None;
        }
        self.active.drains.fetch_add(1, Ordering::Release);
        Some(Drain(self.active.clone()))
    }

    pub fn writing(&self) -> bool {
        self.active.writers.load(Ordering::Acquire) != 0
    }

    pub fn pinned(&self) -> bool {
        self.sources()
            .any(|m| m.exports.load(Ordering::Acquire) != 0)
    }

    pub fn detach_decided(&mut self, through: u64) -> Vec<Arc<MemTable<C>>> {
        debug_assert!(!self.pinned() && !self.writing());
        self.frozen
            .extract_if(.., |m| {
                m.decided_through.get().is_some_and(|&v| v <= through)
            })
            .collect()
    }
    pub fn prune(&mut self) -> bool {
        self.published.take_if(|m| m.is_empty());
        self.frozen.retain(|m| !m.is_empty());
        self.published.is_none()
            && self.frozen.is_empty()
            && !self.writing()
            && self.active.is_empty()
    }
}
impl<C: Default + Clone> Tablet<C> {
    pub fn try_reserve_one(&self, key: &[u8]) -> Admission<C, (C, bool, WritePin<C>)> {
        let (rows, pin) = self.try_begin_write()?;
        let (chain, inserted) = rows.reserve(key, true);
        Ok((chain, inserted, pin))
    }
    pub fn pin(&self) -> Option<Cursor<C>> {
        Cursor::new(self.sources())
    }
    /// Move the oldest contiguous published prefix for one key. Holes must
    /// stay in generation order until the older resident history is gone.
    pub fn publish_prefix(
        &mut self,
        key: &[u8],
        mut count: usize,
        mut join: impl FnMut(&C, C),
    ) -> usize
    where
        C: Clone,
    {
        debug_assert!(!self.pinned() && !self.writing());

        let published = self.published.get_or_insert_with(Default::default);
        let (target, new_key) = published.reserve(key, false);
        let mut removed = 0;
        for m in self.frozen.iter().chain(std::iter::once(&self.active)) {
            if count == 0 {
                break;
            }
            if m.rows.contains_key(key) {
                join(&target, m.remove(key).1);
                count -= 1;
                removed += 1;
            }
        }
        debug_assert_eq!(count, 0);
        removed - usize::from(new_key)
    }

    pub fn freeze(&mut self, decided_through: Option<u64>) -> Result<Option<Cursor<C>>, Busy> {
        if self.writing() {
            return Err(Busy);
        }
        if !self.active.is_empty() {
            if let Some(end) = decided_through {
                self.active
                    .decided_through
                    .set(end)
                    .expect("only the active generation can be sealed");
            }
            self.frozen.push(std::mem::take(&mut self.active));
        }
        Ok(Cursor::new(self.older()))
    }
}

#[derive(Debug)]
pub struct Busy;
pub type Chains<C> = SmallVec<[C; 1]>;
pub struct Read<'a, C>(SmallVec<[&'a MemTable<C>; 1]>);
// One lookahead per source. On equal keys visit older sources first in
// either direction, so callers can always walk a history newest first.
#[derive(PartialEq, Eq)]
struct Head {
    key: Arc<[u8]>,
    source: usize,
    reverse: bool,
}

impl Ord for Head {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        if self.reverse != other.reverse {
            return self.reverse.cmp(&other.reverse);
        }
        let order = self.key.cmp(&other.key);
        (if self.reverse { order } else { order.reverse() })
            .then_with(|| other.source.cmp(&self.source))
    }
}

impl PartialOrd for Head {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl<'a, C> Read<'a, C> {
    fn new(sources: impl Iterator<Item = &'a Arc<MemTable<C>>>) -> Self {
        Self(sources.map(Arc::as_ref).collect())
    }
}
impl<C: Clone> Read<'_, C> {
    pub fn lookup(&self, key: &[u8]) -> Chains<C> {
        self.0.iter().rev().filter_map(|r| r.get(key)).collect()
    }
    /// Keep at most one head per source. Equal keys keep generation order
    /// even when the user requests descending keys.
    pub fn range<'b>(
        &'b self,
        bounds: (Bound<&'b [u8]>, Bound<&'b [u8]>),
        reverse: bool,
    ) -> impl Iterator<Item = (Arc<[u8]>, Chains<C>)> + 'b {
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
                if let Some((key, _)) = iter.peek() {
                    heads.push(Head {
                        key: key.clone(),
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
            let key = leader.as_ref()?.key.clone();
            let mut chains = Chains::new();
            while let Some(head) = leader.as_mut() {
                if head.key != key {
                    break;
                }
                let iter = &mut inputs[head.source];
                chains.push(iter.next().unwrap().1);
                if let Some((next, _)) = iter.peek() {
                    head.key = next.clone();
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

pub struct Cursor<C> {
    sources: Vec<Arc<MemTable<C>>>,
    last: Arc<[u8]>,
    next: Option<Arc<[u8]>>,
}

impl<C> Drop for Cursor<C> {
    fn drop(&mut self) {
        for table in &self.sources {
            table.exports.fetch_sub(1, Ordering::Release);
        }
    }
}

pub type Page<C> = Vec<(Arc<[u8]>, SmallVec<[C; 1]>)>;

impl<C: Clone> Cursor<C> {
    fn new<'a>(sources: impl Iterator<Item = &'a Arc<MemTable<C>>>) -> Option<Self>
    where
        C: 'a,
    {
        let sources: Vec<_> = sources.cloned().collect();
        let rows = Read::new(sources.iter());

        let first = rows
            .0
            .iter()
            .filter_map(|r| r.range(..).next().map(|(k, _)| k))
            .min()?;
        let last = rows
            .0
            .iter()
            .filter_map(|r| r.range(..).next_back().map(|(k, _)| k))
            .max()?;
        for m in &sources {
            m.exports.fetch_add(1, Ordering::Relaxed);
        }
        drop(rows);
        Some(Self {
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
        let rows = Read::new(self.sources.iter());
        let mut keys = rows.range(
            (Bound::Included(&start), Bound::Included(&self.last)),
            false,
        );
        let batch = keys.by_ref().take(max_keys).collect();
        self.next = keys.next().map(|(key, _)| key.clone());
        Some(batch)
    }
}
