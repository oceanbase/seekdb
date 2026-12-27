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

//! Selected tablet pages. The directory contains one digest per populated
//! page. Readers can fault in one immutable page without restoring a second
//! tablet directory. Capture retains replaced pages until acknowledgment:
//! the backend may already contain their successors while readers still use
//! the old generation.
use super::*;
use std::collections::VecDeque;
use std::sync::{atomic::{AtomicU16, Ordering}, Arc, Mutex, RwLock, Weak};

pub type PageSource = Arc<dyn Fn(&[u8]) -> Result<Vec<u8>> + Send + Sync>;
// Weak references keep the Arc allocation alive. Keep the payload in
// the Vec's separate allocation so a cold slot retains no page bytes.
type Bytes = Arc<Vec<u8>>;

struct Slot {
    digest: Digest,
    data: Mutex<Weak<Vec<u8>>>,
}

#[derive(Default)]
pub(crate) struct Pages {
    source: std::sync::OnceLock<PageSource>,
    populated: AtomicU16,
    slots: RwLock<BTreeMap<Key, Slot>>,
    recent: Mutex<VecDeque<Bytes>>,
}

impl RecordSection {
    pub(super) fn paged(self) -> bool {
        matches!(self, PhysicalDependency | DiscardedVersion | LiveTablet)
    }
    fn width(self) -> usize {
        match self {
            PhysicalDependency => 32,
            DiscardedVersion => 16,
            LiveTablet => 8,
            _ => unreachable!(),
        }
    }
}

fn word(row: &[u8]) -> u64 {
    u64::from_le_bytes(row[..8].try_into().unwrap())
}

fn proof(row: &[u8]) -> TabletPublication {
    TabletPublication {
        tablet: TabletId(word(row)),
        from_exclusive: word(&row[8..]),
        through: word(&row[16..]),
        replay_lsn: word(&row[24..]),
    }
}

impl Pages {
    pub(crate) fn enabled(&self) -> bool {
        self.source.get().is_some()
    }

    pub(crate) fn attach(&self, source: PageSource, tracker: &RecordTracker) -> Result<()> {
        self.source
            .set(source)
            .map_err(|_| Error::InvalidCheckpoint)?;
        self.install(tracker.selected.iter().map(|(&k, &d)| (k, Some(d))));
        Ok(())
    }

    fn install(&self, updates: impl Iterator<Item = (Key, Option<Digest>)>) {
        let mut slots = self.slots.write().unwrap();
        for (key, digest) in updates.filter(|(k, _)| k.0.paged()) {
            if let Some(digest) = digest {
                slots.insert(
                    key,
                    Slot {
                        digest,
                        data: Mutex::new(Weak::new()),
                    },
                );
            } else {
                slots.remove(&key);
            }
        }
        // Foreground admission asks about discarded versions and physical
        // dependencies on every insert. Publish absence with the directory
        // update so empty sections need no shared lock on the read path.
        let mut populated = 0;
        for section in RecordSection::ALL.into_iter().filter(|s| s.paged()) {
            if slots.range((section, 0)..=(section, u64::MAX)).next().is_some() {
                populated |= 1 << section as u8;
            }
        }
        self.populated.store(populated, Ordering::Release);
    }

    pub(crate) fn acknowledge(&self, records: &CheckpointRecords) {
        self.install(records.updates.iter().copied());
    }

    fn read(&self, key: Key, slot: &Slot) -> Result<Bytes> {
        let mut cached = slot.data.lock().unwrap();
        if let Some(page) = cached.upgrade() {
            return Ok(page);
        }
        let bytes: Bytes = (self.source.get().unwrap())(&encode_key(key))?.into();
        if key.0.rows(&bytes)? != slot.digest.rows
            || crc64(&bytes) != slot.digest.hash
            || key.0.key(&bytes)? != key
        {
            return Err(Error::InvalidCheckpoint);
        }
        let mut last = 0;
        for row in bytes.chunks_exact(key.0.width()) {
            let id = word(row);
            if id <= last || id >> PAGE_BITS != key.1 {
                return Err(Error::InvalidCheckpoint);
            }
            last = id;
        }
        *cached = Arc::downgrade(&bytes);
        let mut recent = self.recent.lock().unwrap();
        if recent.len() == 256 {
            recent.pop_front();
        }
        recent.push_back(bytes.clone());
        Ok(bytes)
    }

    fn lookup<V>(
        &self,
        section: RecordSection,
        id: TabletId,
        decode: impl FnOnce(&[u8]) -> V,
    ) -> Result<Option<V>> {
        if !self.enabled() || self.populated.load(Ordering::Acquire) & (1 << section as u8) == 0 {
            return Ok(None);
        }
        let key = (section, id.0 >> PAGE_BITS);
        let slots = self.slots.read().unwrap();
        let Some(slot) = slots.get(&key) else {
            return Ok(None);
        };
        let data = self.read(key, slot)?;
        let width = section.width();
        let (mut lo, mut hi) = (0, data.len() / width);
        while lo < hi {
            let mid = (lo + hi) / 2;
            let row = &data[mid * width..][..width];
            match word(row).cmp(&id.0) {
                std::cmp::Ordering::Less => lo = mid + 1,
                std::cmp::Ordering::Greater => hi = mid,
                std::cmp::Ordering::Equal => return Ok(Some(decode(row))),
            }
        }
        Ok(None)
    }

    pub(crate) fn contains_live(&self, id: TabletId) -> Result<bool> {
        Ok(self.lookup(LiveTablet, id, |_| ())?.is_some())
    }

    pub(crate) fn has_coverage_pages(&self) -> bool {
        let coverage = (1 << PhysicalDependency as u8) | (1 << DiscardedVersion as u8);
        self.populated.load(Ordering::Acquire) & coverage != 0
    }

    pub(crate) fn dependency(&self, id: TabletId) -> Result<Option<TabletPublication>> {
        self.lookup(PhysicalDependency, id, proof)
    }
    pub(crate) fn discarded(&self, id: TabletId) -> Result<Option<u64>> {
        self.lookup(DiscardedVersion, id, |row| word(&row[8..]))
    }

    /// Materialize only the topology pages for catalog ownership checks.
    pub(crate) fn collect_live(&self, live: &mut BTreeSet<TabletId>) -> Result<()> {
        let slots = self.slots.read().unwrap();
        for (&key, slot) in slots.iter().filter(|(key, _)| key.0 == LiveTablet) {
            let bytes = self.read(key, slot)?;
            live.extend(bytes.chunks_exact(LiveTablet.width()).map(|row| TabletId(word(row))));
        }
        Ok(())
    }

    pub(in crate::checkpoint) fn merge(
        &self,
        delta: Option<&TransactionCut>,
        dependencies: &mut BTreeMap<TabletId, TabletPublication>,
        discarded: &mut BTreeMap<TabletId, u64>,
        live: &mut BTreeSet<TabletId>,
    ) -> Result<Vec<Bytes>> {
        let slots = self.slots.read().unwrap();
        let mut retained = Vec::new();

        let mut visit = |key: Key, slot: &Slot| -> Result<()> {
            let bytes = self.read(key, slot)?;
            for row in bytes.chunks_exact(key.0.width()) {
                let id = TabletId(word(row));
                match key.0 {
                    PhysicalDependency => {
                        let old = proof(row);
                        if !dependencies.get(&id).is_some_and(|new| new.covers(old)) {
                            dependencies.insert(id, old);
                        }
                    }
                    DiscardedVersion => {
                        let v = discarded.entry(id).or_default();
                        *v = (*v).max(word(&row[8..]));
                    }
                    LiveTablet => {
                        live.insert(id);
                    }
                    _ => unreachable!(),
                }
            }
            if delta.is_some() {
                retained.push(bytes);
            }
            Ok(())
        };
        if let Some(cut) = delta {
            for &key in cut.old.keys().filter(|k| k.0.paged()) {
                if let Some(slot) = slots.get(&key) {
                    visit(key, slot)?;
                }
            }
        } else {
            for (&key, slot) in slots.iter() {
                visit(key, slot)?;
            }
        }

        Ok(retained)
    }
}

impl RecordTracker {
    pub(crate) fn clean_storage_page(&self, page: u64) -> bool {
        !self.dirty.contains_key(&(PhysicalDependency, page))
    }
    pub(crate) fn clean_topology_page(&self, page: u64) -> bool {
        !self.dirty.contains_key(&(LiveTablet, page))
    }
}

impl CheckpointRecords {
    pub(crate) fn physical_pages(&self) -> impl Iterator<Item = u64> + '_ {
        self.updates
            .iter()
            .filter_map(|&((k, p), _)| (k == PhysicalDependency).then_some(p))
    }

    pub(crate) fn live_pages(&self) -> impl Iterator<Item = u64> + '_ {
        self.updates
            .iter()
            .filter_map(|&((k, p), _)| (k == LiveTablet).then_some(p))
    }

    pub fn is_page(name: &[u8]) -> bool {
        name.first().is_some_and(|&tag| {
            RecordSection::ALL
                .iter()
                .any(|&s| s as u8 == tag && s.paged())
        })
    }

    pub fn page_descriptors(&self) -> impl Iterator<Item = (Vec<u8>, [u8; 16])> + '_ {
        self.updates.iter().filter_map(|&(key, d)| {
            let d = d.filter(|_| key.0.paged())?;
            let mut bytes = [0; 16];
            bytes[..8].copy_from_slice(&d.rows.to_le_bytes());
            bytes[8..].copy_from_slice(&d.hash.to_le_bytes());
            Some((encode_key(key), bytes))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selected_pages_become_visible_and_retire_independently() {
        let pages = Pages::default();
        let id = TabletId(41);
        let key = (DiscardedVersion, 0);
        let live = (LiveTablet, 0);
        let bytes = id.0.to_le_bytes();
        let data = [bytes, 73_u64.to_le_bytes()].concat();
        let digest = Digest { rows: 1, hash: crc64(&data) };
        let topology = Digest { rows: 1, hash: crc64(&bytes) };
        let mut tracker = RecordTracker::default();
        tracker.selected.insert(live, topology);
        pages.attach(Arc::new(move |k| {
            if k == encode_key(key) {
                Ok(data.clone())
            } else {
                assert_eq!(k, encode_key(live));
                Ok(bytes.to_vec())
            }
        }), &tracker).unwrap();

        assert!(pages.contains_live(id).unwrap());
        assert_eq!(pages.discarded(id).unwrap(), None);
        pages.install([(key, Some(digest))].into_iter());
        assert_eq!(pages.discarded(id).unwrap(), Some(73));
        assert!(pages.contains_live(id).unwrap());
        pages.install([(live, None)].into_iter());
        assert!(!pages.contains_live(id).unwrap());
        assert_eq!(pages.discarded(id).unwrap(), Some(73));
        pages.install([(key, None)].into_iter());
        assert_eq!(pages.discarded(id).unwrap(), None);
    }
}
