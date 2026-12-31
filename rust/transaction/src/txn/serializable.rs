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

//! Serializable snapshot isolation. Accumulate predicate reads locally and
//! check both directions of rw-antidependencies at commit admission.
//! The admission lock orders writing transactions exactly as their WAL
//! decisions. The publication lock advances the visible order with the
//! snapshot. No predicate lock blocks a writer.

use super::{Outcome, ScanRange, TabletId, TxFailure, TxId};
use std::collections::{BTreeMap, BTreeSet};
use std::ops::{Bound, RangeBounds};
use std::sync::{Arc, Mutex, OnceLock};

// Escalating an oversized predicate to the whole tablet can introduce a
// conservative serialization failure, but cannot miss a conflicting write.
const MAX_KEYS: usize = 512;
const MAX_BYTES: usize = 64 * 1024;
// Include a charge per item in addition to key payload. A long snapshot
// can then retain only a bounded amount of detailed committed history.
const HISTORY_BUDGET: usize = 8 * 1024 * 1024;

#[derive(Default)]
struct Reads {
    points: BTreeSet<Vec<u8>>,
    ranges: Vec<(Bound<Vec<u8>>, Bound<Vec<u8>>)>,
    bytes: usize,
    all: bool,
}

impl Reads {
    fn escalate(&mut self) {
        *self = Self {
            all: true,
            ..Self::default()
        };
    }

    fn key(&mut self, key: &[u8]) {
        if self.all || self.points.contains(key) {
            return;
        }
        if self.points.len() == MAX_KEYS || key.len() > MAX_BYTES - self.bytes {
            self.escalate();
        } else {
            self.bytes += key.len();
            self.points.insert(key.to_vec());
        }
    }

    fn range(&mut self, range: &ScanRange<'_>, prior: Option<usize>) {
        use Bound::{Included, Unbounded};
        if self.all || range.limit == 0 {
            return;
        }
        if let (Included(lo), Included(hi)) = (range.lower, range.upper) {
            if lo == hi {
                return self.key(lo);
            }
        }
        if matches!((range.lower, range.upper), (Unbounded, Unbounded)) {
            return self.escalate();
        }
        // Only the original predicate of this scan can cover a restart.
        // An inclusive endpoint may extend a previously exclusive range.
        let covers = |outer: &Bound<Vec<u8>>, inner: Bound<&[u8]>, lower: bool| {
            use Bound::Excluded;
            match (outer, inner) {
                (Unbounded, _) => true,
                (_, Unbounded) => false,
                (Included(a) | Excluded(a), Included(b) | Excluded(b)) => {
                    match a.as_slice().cmp(b) {
                        std::cmp::Ordering::Less => lower,
                        std::cmp::Ordering::Greater => !lower,
                        std::cmp::Ordering::Equal => !matches!((outer, inner), (Excluded(_), Included(_))),
                    }
                }
            }
        };
        if prior.and_then(|slot| self.ranges.get(slot)).is_some_and(|(lo, hi)| {
            covers(lo, range.lower, true) && covers(hi, range.upper, false)
        }) {
            return;
        }
        let size = |b: Bound<&[u8]>| match b {
            Unbounded => 0,
            Included(key) | Bound::Excluded(key) => key.len(),
        };
        let bytes = size(range.lower).saturating_add(size(range.upper));
        if self.ranges.len() == MAX_KEYS || bytes > MAX_BYTES - self.bytes {
            self.escalate();
        } else {
            self.bytes += bytes;
            self.ranges.push((
                range.lower.map(<[u8]>::to_vec),
                range.upper.map(<[u8]>::to_vec),
            ));
        }
    }

    fn contains(&self, key: &[u8]) -> bool {
        self.all
            || self.points.contains(key)
            || self.ranges.iter().any(|(lo, hi)| {
                let bounds = (
                    lo.as_ref().map(Vec::as_slice),
                    hi.as_ref().map(Vec::as_slice),
                );
                RangeBounds::<[u8]>::contains(&bounds, key)
            })
    }
}

#[derive(Default)]
struct Writes {
    // The first surviving write to a key determines its lifetime at rollback.
    keys: BTreeMap<Vec<u8>, u64>,
    bytes: usize,
    all_since: Option<u64>,
}

impl Writes {
    fn key(&mut self, key: &[u8], seq: u64) {
        if self.all_since.is_some() || self.keys.contains_key(key) {
            return;
        }
        if self.keys.len() == MAX_KEYS || key.len() > MAX_BYTES - self.bytes {
            self.all_since = Some(seq);
        } else {
            self.bytes += key.len();
            self.keys.insert(key.to_vec(), seq);
        }
    }

    fn rollback(&mut self, after: u64) {
        self.all_since = self.all_since.filter(|seq| *seq <= after);
        self.keys.retain(|key, seq| {
            if *seq <= after {
                return true;
            }
            self.bytes -= key.len();
            false
        });
    }

    fn is_empty(&self) -> bool {
        self.all_since.is_none() && self.keys.is_empty()
    }
}

#[derive(Default)]
struct Footprint {
    reads: BTreeMap<TabletId, Reads>,
    writes: BTreeMap<TabletId, Writes>,
}

impl Footprint {
    fn read_before(&self, writer: &Self) -> bool {
        writer.writes.iter().any(|(tablet, writes)| {
            self.reads.get(tablet).is_some_and(|reads| {
                writes.all_since.is_some() || writes.keys.keys().any(|key| reads.contains(key))
            })
        })
    }
}

struct Accepted {
    first: u64,
    order: u64,
    first_out: Option<u64>,
    access: Footprint,
    charge: usize,
}

impl Accepted {
    fn charge(access: &Footprint) -> usize {
        let mut total = size_of::<Self>();
        for reads in access.reads.values() {
            total +=
                size_of::<Reads>() + reads.bytes + (reads.points.len() + reads.ranges.len()) * 64;
        }
        for writes in access.writes.values() {
            total += size_of::<Writes>() + writes.bytes + writes.keys.len() * 64;
        }
        total
    }

    /// The first and last orders bound the possible endpoints after
    /// promotion. Combining records may conservatively force a retry.
    fn absorb(&mut self, other: Self) {
        self.first = self.first.min(other.first);
        self.order = self.order.max(other.order);
        self.first_out = self.first_out.into_iter().chain(other.first_out).min();
        for tablet in other.access.reads.into_keys() {
            self.access.reads.entry(tablet).or_default().escalate();
        }
        for tablet in other.access.writes.into_keys() {
            self.access.writes.entry(tablet).or_default().all_since = Some(0);
        }
    }
}

#[derive(Default)]
pub(super) struct History {
    admitted: u64,
    published: u64,
    snapshots: BTreeMap<TxId, u64>,
    accepted: BTreeMap<TxId, Accepted>,
    summary: Option<Accepted>,
    retained: usize,
}

impl History {
    /// Every snapshot-isolation cycle contains A ->rw B ->rw C, with C
    /// the first to commit (possibly A itself). Check the edge that closes
    /// this dangerous structure. For a read-only A, C must already be
    /// visible at A's snapshot. A single anti-dependency is harmless.
    fn admit(&mut self, id: TxId, access: &mut Footprint) -> super::Result<()> {
        let Some(&start) = self.snapshots.get(&id) else {
            return Ok(());
        };
        if self.accepted.contains_key(&id) {
            return Ok(());
        }
        let reader = access.writes.is_empty();
        let mut first_out = None;
        let mut last_in = None;
        for prior in self
            .accepted
            .values()
            .chain(&self.summary)
            .filter(|v| v.order > start)
        {
            if access.read_before(&prior.access) {
                // We are A. B already observed a concurrent write by C.
                if prior.first_out.is_some_and(|c| !reader || c <= start) {
                    return Err(TxFailure::Serialization.into());
                }
                let earliest = prior.first.max(start + 1);
                first_out = Some(first_out.map_or(earliest, |n: u64| n.min(earliest)));
            }
            if prior.access.read_before(access) {
                last_in = Some(last_in.map_or(prior.order, |n: u64| n.max(prior.order)));
            }
        }
        // We are B. Both endpoints have reached admission, C before A.
        if matches!((first_out,last_in),(Some(c), Some(a)) if c <= a) {
            return Err(TxFailure::Serialization.into());
        }
        let order = if reader {
            // Read-only endpoints can matter only for older snapshots.
            start
        } else {
            self.admitted = self
                .admitted
                .checked_add(1)
                .ok_or(super::Error::Exhausted)?;
            self.admitted
        };
        let charge = Accepted::charge(access);
        self.retained += charge;
        self.accepted.insert(
            id,
            Accepted {
                first: order,
                order,
                first_out,
                access: std::mem::take(access),
                charge,
            },
        );
        Ok(())
    }

    fn finish(&mut self, id: TxId, outcome: Outcome) {
        self.snapshots.remove(&id);
        if matches!(outcome, Outcome::Committed { .. }) {
            if let Some(record) = self.accepted.get(&id) {
                self.published = self.published.max(record.order);
            }
        } else if let Some(record) = self.accepted.remove(&id) {
            self.retained -= record.charge;
        }
        let oldest = self
            .snapshots
            .values()
            .copied()
            .min()
            .unwrap_or(self.published);
        if self
            .summary
            .as_ref()
            .is_some_and(|record| record.order <= oldest)
        {
            self.summary = None;
        }
        for (_, old) in self
            .accepted
            .extract_if(.., |_, record| record.order <= oldest)
        {
            self.retained -= old.charge;
        }
        if self.retained > HISTORY_BUDGET {
            // A pending writer can still abort. Its footprint cannot be
            // summarized until publication removes it from snapshots.
            let committed = self
                .accepted
                .extract_if(.., |id, _| !self.snapshots.contains_key(id));
            for (_, old) in committed {
                self.retained -= old.charge;
                self.summary
                    .get_or_insert_with(|| Accepted {
                        first: old.first,
                        order: old.order,
                        first_out: None,
                        access: Footprint::default(),
                        charge: 0,
                    })
                    .absorb(old);
            }
        }
    }
}

/// Only SERIALIZABLE transactions allocate this state. Statements and
/// parallel readers borrow it through their existing snapshot handles.
pub(super) struct Tracking {
    id: TxId,
    history: Arc<Mutex<History>>,
    access: Mutex<Footprint>,
}

impl Tracking {
    pub(super) fn new(id: TxId, history: &Arc<Mutex<History>>) -> Arc<Self> {
        Arc::new(Self {
            id,
            history: history.clone(),
            access: Mutex::default(),
        })
    }

    pub(super) fn pin_from(&self, owner: TxId) -> bool {
        let mut history = self.history.lock().unwrap();
        let Some(&start) = history.snapshots.get(&owner) else { return false };
        history.snapshots.insert(self.id, start);
        true
    }

    pub(super) fn pin(&self) {
        let mut history = self.history.lock().unwrap();
        let start = history.published;
        history.snapshots.insert(self.id, start);
    }

    pub(super) fn points(&self, tablet: TabletId, keys: &[&[u8]]) {
        if keys.is_empty() {
            return;
        }
        let mut access = self.access.lock().unwrap();
        let reads = access.reads.entry(tablet).or_default();
        for key in keys {
            reads.key(key);
        }
    }

    pub(super) fn scan(&self, tablet: TabletId, range: &ScanRange<'_>, scan: Option<&OnceLock<(TabletId, usize)>>) {
        let mut access = self.access.lock().unwrap();
        let reads = access.reads.entry(tablet).or_default();
        let prior = scan.and_then(OnceLock::get).filter(|(id, _)| *id == tablet).map(|(_, slot)| *slot);
        // Ranges only append until escalation discards the entire set.
        let next = reads.ranges.len();
        reads.range(range, prior);
        if let Some(scan) = scan.filter(|_| reads.ranges.len() > next) {
            let _ = scan.set((tablet, next));
        }
    }

    pub(super) fn table(&self, tablet: TabletId) {
        self.access
            .lock()
            .unwrap()
            .reads
            .entry(tablet)
            .or_default()
            .escalate();
    }

    pub(super) fn write<'a>(
        &self,
        tablet: TabletId,
        first: u64,
        keys: impl Iterator<Item = &'a [u8]>,
    ) {
        let mut access = self.access.lock().unwrap();
        let writes = access.writes.entry(tablet).or_default();
        for (seq, key) in (first..).zip(keys) {
            writes.key(key, seq);
        }
    }

    pub(super) fn rollback(&self, after: u64) {
        // Keep read dependencies even when a subtransaction rolls back.
        self.access.lock().unwrap().writes.retain(|_, writes| {
            writes.rollback(after);
            !writes.is_empty()
        });
    }

    pub(super) fn admit(&self) -> super::Result<()> {
        let mut access = self.access.lock().unwrap();
        self.history.lock().unwrap().admit(self.id, &mut access)
    }

    pub(super) fn finish(&self, outcome: Outcome) {
        self.history.lock().unwrap().finish(self.id, outcome);
    }
}
