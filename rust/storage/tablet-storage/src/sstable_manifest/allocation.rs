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

//! The manifest and allocation map share one commit. Queue offsets are
//! physical publication progress, independent of MVCC and checkpoint SCNs.
use super::*;
use storage_io::{
    BlockId,
    bitmap::{space_checksum, Bitmap, Summary, SHARD_PAGES},
};
use storage_metadata::{Snapshot, Transaction, Range};
use std::{collections::VecDeque, sync::Weak};

pub(super) const HEADER: &[u8] = &[12];
const SUMMARY: u8 = 13;
const BITS: u8 = 14;
const RETIRE: u8 = 15;
const BATCH: usize = 240;
const PAGE: u64 = storage_io::HEADER_PAGE_SIZE as u64;

fn key(kind: u8, n: u64) -> [u8; 9] {
    let mut k = [kind; 9];
    k[1..].copy_from_slice(&n.to_be_bytes());
    k
}
fn number(b: &[u8]) -> Result<u64> {
    Ok(u64::from_le_bytes(b.try_into().map_err(|_| Error::Corrupt)?))
}
fn checked(b: &[u8], seed: u64) -> Result<&[u8]> {
    let (data, hash) = b.split_last_chunk::<8>().ok_or(Error::Corrupt)?;
    if space_checksum(seed, data) != number(hash)? {
        return Err(Error::Corrupt);
    }
    Ok(data)
}
fn seal(mut b: Vec<u8>, seed: u64) -> Vec<u8> {
    b.extend_from_slice(&space_checksum(seed, &b).to_le_bytes());
    b
}

#[derive(Clone, Copy, Default)]
struct Header {
    generation: u64,
    epoch: u64,
    front: u64,
    back: u64,
    count: u64,
    digest: u64,
}
impl Header {
    fn encode(self) -> Vec<u8> {
        let mut b = b"SPACE001".to_vec();
        for n in [
            self.generation,
            self.epoch,
            self.front,
            self.back,
            self.count,
            self.digest,
        ] {
            b.extend_from_slice(&n.to_le_bytes());
        }
        seal(b, 0)
    }
    fn decode(b: &[u8]) -> Result<Self> {
        let data = checked(b, 0)?;
        if data.len() != 56 || &data[..8] != b"SPACE001" {
            return Err(Error::Corrupt);
        }
        let get = |i| number(&data[i..i + 8]);
        let h = Self {
            generation: get(8)?,
            epoch: get(16)?,
            front: get(24)?,
            back: get(32)?,
            count: get(40)?,
            digest: get(48)?,
        };
        if h.front > h.back || h.epoch == 0 || h.generation == 0 {
            return Err(Error::Corrupt);
        }
        Ok(h)
    }
}
fn digest(n: u64, s: Summary) -> u64 {
    space_checksum(0, &[&n.to_le_bytes()[..], &s.encode()[..]].concat()).rotate_left((n % 64) as u32)
}

#[derive(Default)]
pub(super) struct Space {
    head: Header,
    // A table removed at E may still read any extent transferred through
    // subsequent replacements. The oldest such table blocks all later frees.
    readers: VecDeque<(u64, Weak<()>)>,
    // Bound stale entries behind a long-lived reader without scanning all
    // readers on each publication.
    prune_at: usize,
}

impl Space {
    pub fn open(
        metadata: &storage_metadata::Store,
        snapshot: &Snapshot,
        file: &mut UnmarkedBlockFile,
        live: bool,
    ) -> Result<Arc<Mutex<Self>>> {
        let header = snapshot.get(HEADER)?;
        if live && header.is_none() {
            return Err(Error::Corrupt);
        }
        let head = header
            .as_deref()
            .map(Header::decode)
            .transpose()?
            .unwrap_or_default();
        let mut summaries = BTreeMap::new();
        let mut hash = 0;
        let mut keys = snapshot.scan_keys(Range::prefix(&[BITS]))?;
        for entry in snapshot.scan(Range::prefix(&[SUMMARY]))? {
            let (k, v) = entry?;
            let n = u64::from_be_bytes(k[1..].try_into().map_err(|_| Error::Corrupt)?);
            if keys.next().transpose()?.as_deref() != Some(&key(BITS, n)) {
                return Err(Error::Corrupt);
            }
            let s = Summary::decode(&v)?;
            hash ^= digest(n, s);
            summaries.insert(usize::try_from(n).map_err(|_| Error::Corrupt)?, s);
        }
        if keys.next().transpose()?.is_some()
            || hash != head.digest
            || summaries.len() as u64 != head.count
            || (live || head.front < head.back) && summaries.is_empty()
        {
            return Err(Error::Corrupt);
        }
        let mut next = head.front;
        for k in snapshot.scan_keys(Range::prefix(&[RETIRE]))? {
            if k? != key(RETIRE, next) || next >= head.back {
                return Err(Error::Corrupt);
            }
            next += 1;
        }
        if next != head.back {
            return Err(Error::Corrupt);
        }
        let store = metadata.clone();
        let publication = Arc::new(Mutex::new(Self {
            head,
            readers: VecDeque::new(),
            prune_at: 1024,
        }));
        let selection = Arc::clone(&publication);
        file.use_bitmap(head.generation, summaries, move |n| {
            // Publication can have committed the new bytes while the allocator
            // still has the prior summary. Pair the snapshot with installation.
            // The allocator drops its own lock before invoking this loader.
            let snapshot = {
                let _guard = selection.lock().map_err(|_| BlockError::InvalidHeader)?;
                store.snapshot().map_err(|_| BlockError::InvalidHeader)?
            };
            Bitmap::decode(
                snapshot
                    .get(&key(BITS, n as u64))
                    .map_err(|_| BlockError::InvalidHeader)?
                    .ok_or(BlockError::InvalidHeader)?,
            )
        })?;
        Ok(publication)
    }

    fn check_head(&self, txn: &Transaction<'_>) -> Result<()> {
        let expected = (self.head.epoch != 0).then(|| self.head.encode());
        if txn.get(HEADER)? != expected {
            return Err(Error::Corrupt);
        }
        Ok(())
    }

    pub fn prepare(
        &self,
        file: &BlockFile,
        txn: &mut Transaction<'_>,
        delta: Delta,
    ) -> Result<Option<Install>> {
        if delta.added.is_empty() && delta.removed.is_empty() {
            return Ok(None);
        }
        self.check_head(txn)?;
        let mut head = self.head;
        head.epoch = head.epoch.checked_add(1).ok_or(Error::Corrupt)?;
        let mut old = BTreeMap::new();
        let mut guards = Vec::new();
        for table in delta.removed {
            guards.push(table.retirement_guard());
            for id in table.physical_ids()? {
                if old.insert(id.offset(), id).is_some() {
                    return Err(Error::Corrupt);
                }
            }
        }
        let mut ids = Vec::new();
        for table in &delta.added {
            for id in table.physical_ids()? {
                match old.remove(&id.offset()) {
                    Some(prior) if prior == id => continue,
                    Some(_) => return Err(Error::Corrupt),
                    None => ids.push(id),
                }
                head.generation = head.generation.max(id.generation());
            }
        }
        file.verify_reservations(&ids)?;
        ids.sort_unstable_by_key(|id| id.offset());
        let ranges = extents(file, ids.iter().copied())?;
        let changes = edit(txn, &mut head, &ranges, true)?;
        let retired = extents(file, old.into_values())?;
        for part in retired.chunks(BATCH) {
            let mut b = head.epoch.to_le_bytes().to_vec();
            for &(start, end) in part {
                b.extend_from_slice(&(start as u64).to_le_bytes());
                b.extend_from_slice(&(end as u64).to_le_bytes());
            }
            txn.put(&key(RETIRE, head.back), &seal(b, head.back))?;
            head.back = head.back.checked_add(1).ok_or(Error::Corrupt)?;
        }
        txn.put(HEADER, &head.encode())?;
        Ok(Some(Install {
            head,
            changes,
            ids,
            guards,
            tables: delta.added,
        }))
    }

    pub fn pending(&mut self) -> bool {
        while self.readers.front().is_some_and(|(_, g)| g.strong_count() == 0) {
            self.readers.pop_front();
        }
        self.head.front < self.head.back
    }

    pub fn reclaim(&self, file: &BlockFile, txn: &mut Transaction<'_>) -> Result<Option<Install>> {
        self.check_head(txn)?;
        let mut head = self.head;
        let mut spans = Vec::new();
        while head.front < head.back && spans.len() < BATCH {
            let k = key(RETIRE, head.front);
            let data = txn.get(&k)?.ok_or(Error::Corrupt)?;
            let (epoch, ranges) = retirement(head, &data, head.front)?;
            if self.readers.front().is_some_and(|(e, _)| *e <= epoch)
                || ranges.iter().any(|&(a, b)| file.pages_in_use(a, b))
            {
                break;
            }
            if !txn.delete(&k)? {
                return Err(Error::Corrupt);
            }
            spans.extend(ranges);
            head.front += 1;
        }
        if spans.is_empty() {
            return Ok(None);
        }
        spans.sort_unstable();
        let changes = edit(txn, &mut head, &spans, false)?;
        txn.put(HEADER, &head.encode())?;
        Ok(Some(Install {
            head,
            changes,
            ids: Vec::new(),
            guards: Vec::new(),
            tables: Vec::new(),
        }))
    }

    pub fn install(&mut self, file: &BlockFile, prepared: Install) {
        let Install {
            head,
            changes,
            ids,
            guards,
            tables,
        } = prepared;
        file.install_bitmap(changes, &ids);
        for table in tables {
            table.installed();
        }
        self.head = head;
        self.pending();
        self.readers.extend(guards.into_iter().map(|g| (head.epoch, g)));
        if self.readers.len() >= self.prune_at {
            self.readers.retain(|(_, g)| g.strong_count() != 0);
            self.readers.shrink_to_fit();
            self.prune_at = self.readers.len().saturating_mul(2).max(1024);
        }
    }
}

type Span = (usize, usize);
fn extents(file: &BlockFile, ids: impl Iterator<Item = BlockId>) -> Result<Vec<Span>> {
    let mut out: Vec<Span> = Vec::new();
    for id in ids {
        let a = (id.offset() / PAGE) as usize;
        let b = a + (id.allocated_bytes(file.block_size()) / PAGE) as usize;
        if let Some(last) = out.last_mut() {
            if a < last.1 {
                return Err(Error::Corrupt);
            }
            if last.1 == a && last.0 / SHARD_PAGES == (b - 1) / SHARD_PAGES {
                last.1 = b;
                continue;
            }
        }
        out.push((a, b));
    }
    Ok(out)
}

fn retirement(h: Header, b: &[u8], id: u64) -> Result<(u64, Vec<Span>)> {
    let b = checked(b, id)?;
    let (epoch, b) = b.split_first_chunk::<8>().ok_or(Error::Corrupt)?;
    let epoch = number(epoch)?;
    if epoch == 0 || epoch > h.epoch || b.is_empty() || !b.len().is_multiple_of(16) || b.len() > 16 * BATCH {
        return Err(Error::Corrupt);
    }
    let mut spans = Vec::new();
    for pair in b.chunks_exact(16) {
        let a = usize::try_from(number(&pair[..8])?).map_err(|_| Error::Corrupt)?;
        let end = usize::try_from(number(&pair[8..])?).map_err(|_| Error::Corrupt)?;
        if a == 0 || a >= end || a / SHARD_PAGES != (end - 1) / SHARD_PAGES {
            return Err(Error::Corrupt);
        }
        spans.push((a, end));
    }
    Ok((epoch, spans))
}

type Change = (usize, Summary, Bitmap);
fn edit(txn: &mut Transaction<'_>, head: &mut Header, spans: &[Span], allocate: bool) -> Result<Vec<Change>> {
    let mut changes = Vec::new();
    for group in spans.chunk_by(|a, b| a.0 / SHARD_PAGES == b.0 / SHARD_PAGES) {
        let n = group[0].0 / SHARD_PAGES;
        let bits = key(BITS, n as u64);
        let summary = key(SUMMARY, n as u64);
        let mut page = match (txn.get(&bits)?, txn.get(&summary)?) {
            (None, None) if allocate => Bitmap::empty(),
            (Some(bytes), Some(raw)) => {
                let page = Bitmap::decode(bytes)?;
                let s = Summary::decode(&raw)?;
                if page.summary() != s {
                    return Err(Error::Corrupt);
                }
                head.count = head.count.checked_sub(1).ok_or(Error::Corrupt)?;
                head.digest ^= digest(n as u64, s);
                page
            }
            _ => return Err(Error::Corrupt),
        };
        for &(a, b) in group {
            page.change(a % SHARD_PAGES, b - n * SHARD_PAGES, allocate)?
        }
        let s = page.summary();
        if s.used() == 0 {
            txn.delete(&summary)?;
            txn.delete(&bits)?;
        } else {
            head.count += 1;
            head.digest ^= digest(n as u64, s);
            txn.put(&summary, &s.encode())?;
            txn.put(&bits, page.bytes())?;
        }
        changes.push((n, s, page));
    }
    Ok(changes)
}

pub(super) struct Install {
    head: Header,
    changes: Vec<Change>,
    ids: Vec<BlockId>,
    guards: Vec<Weak<()>>,
    tables: Vec<Arc<sstable::Sstable>>,
}

#[derive(Default)]
pub(super) struct Delta {
    added: Vec<Arc<sstable::Sstable>>,
    removed: Vec<Arc<sstable::Sstable>>,
}
impl Delta {
    pub fn replace(&mut self, prior: &[Arc<sstable::Sstable>], new: &[Arc<sstable::Sstable>]) {
        let mut old: BTreeMap<_, _> = prior.iter().map(|t| (identity(t.reference()), t)).collect();
        for t in new {
            if old.remove(&identity(t.reference())).is_none() {
                self.added.push(t.clone())
            }
        }
        self.removed.extend(old.into_values().cloned());
    }
}

impl Store {
    /// Offline verification. Serialize with publication, but never hold
    /// the view lock while reading object contents or metadata.
    pub fn scrub(&self) -> Result<()> {
        let space = self.publication()?;
        let snapshot = self.metadata.snapshot()?;
        let mut expected = BTreeMap::new();
        let mut mark = |a: usize, b: usize| -> Result<()> {
            let n = a / SHARD_PAGES;
            expected.entry(n).or_insert_with(Bitmap::empty).change(
                a % SHARD_PAGES,
                b - n * SHARD_PAGES,
                true,
            )?;
            Ok(())
        };
        let views: Vec<_> = self.read_state()?.views.values().cloned().collect();
        for view in views {
            for table in &view.tables {
                table.scrub()?;
                for id in table.physical_ids()? {
                    let a = (id.offset() / PAGE) as usize;
                    mark(
                        a,
                        a + (id.allocated_bytes(self.data.block_size()) / PAGE) as usize,
                    )?;
                }
            }
        }
        for id in space.head.front..space.head.back {
            let data = snapshot.get(&key(RETIRE, id))?.ok_or(Error::Corrupt)?;
            for (a, b) in retirement(space.head, &data, id)?.1 {
                mark(a, b)?;
            }
        }
        if space.head.count != expected.len() as u64 {
            return Err(Error::Corrupt);
        }
        for (n, page) in expected {
            if snapshot.get(&key(BITS, n as u64))?.as_deref() != Some(page.bytes())
                || snapshot.get(&key(SUMMARY, n as u64))?.as_deref() != Some(&page.summary().encode())
            {
                return Err(Error::Corrupt);
            }
        }
        Ok(())
    }
}
