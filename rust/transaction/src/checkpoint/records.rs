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

//! One KV key per transaction or ordered page of tablet metadata. The head
//! holds the complete section counts and checksum, including unchanged keys.
//! Only a durable selection consumes dirty markers.
mod pages;
pub use pages::PageSource;
pub(crate) use pages::Pages;
use super::{
    Checkpoint, Decoder, FrozenCheckpoint, OBJECT_LOCK_SIZE, TabletPublication, put_number,
};
use crate::{Error, Result, TabletId, TxId};
use std::{
    collections::{BTreeMap, BTreeSet},
    ops::{Range, RangeInclusive},
};
use checksum::crc64;

const MAGIC: &[u8; 8] = b"TXREC005";
pub(crate) const PAGE_BITS: u32 = 8;
const SECTIONS: usize = 9;

pub(crate) fn page_range(page: u64) -> RangeInclusive<TabletId> {
    let first = page << PAGE_BITS;
    TabletId(first)..=TabletId(first | ((1 << PAGE_BITS) - 1))
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub(super) enum RecordSection {
    Transaction = 1,
    DiscardedVersion,
    RetiredTablet,
    WriteSchema,
    Snapshot,
    WriteReservation,
    ObjectLock,
    PhysicalDependency,
    LiveTablet,
}
use RecordSection::*;

type Key = (RecordSection, u64);

fn encode_key((section, id): Key) -> Vec<u8> {
    let mut key = vec![section as u8];
    key.extend(id.to_be_bytes());
    key
}

impl RecordSection {
    const ALL: [Self; SECTIONS] = [
        Transaction,
        DiscardedVersion,
        RetiredTablet,
        WriteSchema,
        Snapshot,
        WriteReservation,
        ObjectLock,
        PhysicalDependency,
        LiveTablet,
    ];

    fn key(self, value: &[u8]) -> Result<Key> {
        let first = u64::from_le_bytes(
            value
                .get(..8)
                .ok_or(Error::InvalidCheckpoint)?
                .try_into()
                .unwrap(),
        );
        Ok((
            self,
            match self {
                Transaction => first,
                ObjectLock | Snapshot => 0,
                _ => first >> PAGE_BITS,
            },
        ))
    }

    fn rows(self, value: &[u8]) -> Result<u64> {
        let width = match self {
            Transaction => return Ok(1),
            ObjectLock => OBJECT_LOCK_SIZE + 24,
            PhysicalDependency => 32,
            LiveTablet => 8,
            _ => 16,
        };
        if value.is_empty() || !value.len().is_multiple_of(width) {
            return Err(Error::InvalidCheckpoint);
        }
        if !matches!(self, Snapshot | ObjectLock)
            && self.key(value)? != self.key(&value[value.len() - width..])?
        {
            return Err(Error::InvalidCheckpoint);
        }
        Ok((value.len() / width) as u64)
    }
}

#[derive(Default, Clone, Copy, PartialEq, Eq)]
struct Totals {
    keys: u64,
    rows: u64,
    sum: u64,
}

impl Totals {
    fn add(&mut self, digest: Digest) {
        self.rows += digest.rows;
        self.keys += 1;
        self.sum = self.sum.wrapping_add(digest.hash);
    }
    fn remove(&mut self, digest: Digest) {
        self.rows -= digest.rows;
        self.keys -= 1;
        self.sum = self.sum.wrapping_sub(digest.hash);
    }
}

#[derive(Clone, Copy)]
struct Digest {
    rows: u64,
    hash: u64,
}

#[derive(Default)]
pub(crate) struct RecordTracker {
    epoch: u64,
    selected_generation: Option<u64>,
    selected: BTreeMap<Key, Digest>,
    totals: [Totals; SECTIONS],
    dirty: BTreeMap<Key, u64>,
}

pub(crate) struct TransactionCut {
    base: Option<u64>,
    old: BTreeMap<Key, Option<Digest>>,
    totals: [Totals; SECTIONS],
}

impl TransactionCut {
    pub(super) fn is_delta(&self) -> bool {
        self.base.is_some()
    }
    pub(super) fn ids(&self, section: RecordSection) -> impl Iterator<Item = u64> + '_ {
        self.old
            .range((section, 0)..=(section, u64::MAX))
            .map(|(&(_, id), _)| id)
    }
    pub(super) fn includes(&self, section: RecordSection) -> bool {
        !self.is_delta() || self.ids(section).next().is_some()
    }
}

impl RecordTracker {
    pub(crate) fn has_changes(&self) -> bool {
        !self.dirty.is_empty()
    }
    fn touch(&mut self, key: Key) {
        if self.epoch != 0 || self.selected_generation.is_some() {
            self.dirty.insert(key, self.epoch);
        }
    }
    pub(crate) fn mark(&mut self, id: TxId) {
        self.touch((Transaction, id.0));
    }
    pub(crate) fn mark_topology(&mut self, id: TabletId) {
        for section in [LiveTablet, RetiredTablet, WriteSchema, WriteReservation] {
            self.touch((section, id.0 >> PAGE_BITS));
        }
    }
    pub(crate) fn mark_storage(&mut self, id: TabletId) {
        for section in [DiscardedVersion, PhysicalDependency] {
            self.touch((section, id.0 >> PAGE_BITS));
        }
    }
    pub(crate) fn mark_snapshots(&mut self) {
        self.touch((Snapshot, 0));
    }
    pub(crate) fn mark_locks(&mut self) {
        self.touch((ObjectLock, 0));
    }
    pub(crate) fn capture(&mut self, generation: u64) -> TransactionCut {
        self.epoch = generation;
        TransactionCut {
            base: self.selected_generation,
            old: self
                .dirty
                .keys()
                .map(|&key| (key, self.selected.get(&key).copied()))
                .collect(),
            totals: self.totals,
        }
    }
    pub(crate) fn acknowledge(&mut self, records: &CheckpointRecords) -> Result<()> {
        let generation = records.checkpoint.generation;
        if self.selected_generation == Some(generation) {
            return Ok(());
        }
        if records.base != self.selected_generation {
            return Err(Error::InvalidCheckpoint);
        }
        for &(key, digest) in &records.updates {
            if let Some(d) = digest {
                self.selected.insert(key, d);
            } else {
                self.selected.remove(&key);
            }
        }
        self.totals = records.totals;
        self.selected_generation = Some(generation);
        self.dirty.retain(|_, epoch| *epoch >= generation);
        Ok(())
    }
}

/// The selected record directory stores descriptors in place of tablet
/// pages. It is usable only together with its source in Recovery::open_paged.
pub struct CheckpointDirectory {
    pub head: Vec<u8>,
    pub entries: BTreeMap<Vec<u8>, Vec<u8>>,
}

pub struct RestoredCheckpoint {
    pub(crate) image: Vec<u8>,
    pub(crate) tracker: RecordTracker,
}

pub struct CheckpointRecords {
    checkpoint: Checkpoint,
    head: Vec<u8>,
    entries: Vec<(Vec<u8>, Range<usize>)>,
    base: Option<u64>,
    removed_keys: Vec<Vec<u8>>,
    updates: Vec<(Key, Option<Digest>)>,
    totals: [Totals; SECTIONS],
    _prior: Vec<std::sync::Arc<Vec<u8>>>,
    pub(crate) coverage_pages: BTreeSet<u64>,
}

impl FrozenCheckpoint {
    pub(crate) fn into_records(mut self) -> CheckpointRecords {
        let mut cut = self
            .transactions_cut
            .take()
            .expect("native checkpoint has a transaction cut");
        let prior = std::mem::take(&mut self.prior);
        let coverage_pages = cut.ids(PhysicalDependency).collect();
        // The codec reports each count field with an empty span. Coalesce
        // adjacent records while encoding, before allocating any KV keys.
        let mut offsets = [0; SECTIONS];
        let mut spans: Vec<(Key, Range<usize>, u64)> = Vec::new();
        let checkpoint = Checkpoint::encode(self, true, |section, span, image| {
            if span.is_empty() {
                offsets[section as usize - 1] = span.start;
                return;
            }
            let key = section.key(&image[span.clone()]).expect("encoded record");
            if let Some((_, range, count)) = spans.last_mut().filter(|(prev, _, _)| *prev == key)
            {
                range.end = span.end;
                *count += 1;
            } else {
                spans.push((key, span, 1));
            }
        });
        let image = checkpoint.bytes();
        let mut entries = Vec::with_capacity(spans.len());
        let mut updates = Vec::new();
        let mut removed_keys = Vec::new();
        for (&(section, _), old) in &cut.old {
            let Some(old) = *old else { continue };
            cut.totals[section as usize - 1].remove(old);
        }
        for &(key, ref span, rows) in &spans {
            let digest = Digest {
                rows,
                hash: crc64(&image[span.clone()]),
            };
            let old = cut.old.remove(&key);
            debug_assert!(!cut.is_delta() || old.is_some());
            cut.totals[key.0 as usize - 1].add(digest);
            updates.push((key, Some(digest)));
            entries.push((encode_key(key), span.clone()));
        }
        for (key, old) in cut.old {
            if old.is_some() {
                removed_keys.push(encode_key(key));
                updates.push((key, None));
            }
        }
        let mut head = MAGIC.to_vec();
        let mut cursor = 0;
        let mut spans = spans.into_iter().peekable();
        for ((section, offset), total) in
            RecordSection::ALL.into_iter().zip(offsets).zip(cut.totals)
        {
            put_number(&mut head, (offset - cursor) as u64);
            head.extend_from_slice(&image[cursor..offset]);
            put_number(&mut head, total.rows);
            put_number(&mut head, total.keys);
            put_number(&mut head, total.sum);
            cursor = offset + 8;
            while let Some((_, span, _)) = spans.next_if(|((s, _), _, _)| *s == section) {
                cursor = span.end;
            }
        }
        head.extend_from_slice(&image[cursor..image.len() - 8]);
        let checksum = crc64(&head);
        put_number(&mut head, checksum);
        CheckpointRecords {
            checkpoint,
            head,
            entries,
            base: cut.base,
            removed_keys,
            updates,
            totals: cut.totals,
            _prior: prior,
            coverage_pages,
        }
    }
}

impl CheckpointRecords {
    pub(crate) fn checkpoint(&self) -> &Checkpoint {
        &self.checkpoint
    }
    pub fn required_wal_lsn(&self) -> u64 {
        self.checkpoint
            .redo_range
            .map_or(self.replay_lsn(), |range| range.first.lsn)
    }
    pub fn replay_lsn(&self) -> u64 {
        self.checkpoint.replay_lsn()
    }
    pub fn replay_scn(&self) -> u64 {
        self.checkpoint.replay_scn()
    }
    /// Proofs in replaced pages only. Unchanged pages retain their previous proofs.
    pub fn required_publications(&self) -> &[TabletPublication] {
        self.checkpoint.required_publications()
    }
    pub fn head(&self) -> &[u8] {
        &self.head
    }
    pub fn is_delta(&self) -> bool {
        self.base.is_some()
    }
    pub fn is_transaction_key(key: &[u8]) -> bool {
        key.first() == Some(&(Transaction as u8))
    }
    /// Only final decisions are immutable. Preserve the encoded undo ranges
    /// when storage still needs the record after directory reclamation.
    pub fn final_decisions(&self) -> impl Iterator<Item=(TxId,&[u8])> {
        self.entries().filter_map(|(name,bytes)| {
            if !Self::is_transaction_key(name) || bytes[24] == 0 { return None; }
            Some((TxId(u64::from_le_bytes(bytes[..8].try_into().unwrap())),bytes))
        })
    }

    pub fn seal_decision(bytes: &[u8]) -> Vec<u8> {
        let mut value = bytes.to_vec();
        value.extend(crc64(bytes).to_le_bytes());
        value
    }

    pub fn removed_keys(&self) -> impl Iterator<Item = &[u8]> {
        self.removed_keys.iter().map(Vec::as_slice)
    }
    /// Apply deletions and replacements atomically with the head.
    pub fn entries(&self) -> impl ExactSizeIterator<Item = (&[u8], &[u8])> {
        self.entries
            .iter()
            .map(|(key, span)| (key.as_slice(), &self.checkpoint.image[span.clone()]))
    }
    pub fn restore_image(
        head: &[u8],
        entries: impl IntoIterator<Item = (Vec<u8>, Vec<u8>)>,
    ) -> Result<Vec<u8>> {
        Ok(Self::restore_selected(head, entries)?.image)
    }
    pub fn restore_selected(
        head: &[u8],
        entries: impl IntoIterator<Item = (Vec<u8>, Vec<u8>)>,
    ) -> Result<RestoredCheckpoint> {
        Self::restore(head, entries.into_iter(), false).map_err(|_| Error::InvalidCheckpoint)
    }
    /// Page values are supplied by the storage owner on first use.
    pub(crate) fn restore_directory(directory: CheckpointDirectory) -> Result<RestoredCheckpoint> {
        Self::restore(&directory.head, directory.entries.into_iter(), true).map_err(|_| Error::InvalidCheckpoint)
    }

    fn restore(
        head: &[u8],
        mut entries: impl Iterator<Item = (Vec<u8>, Vec<u8>)>,
        paged: bool,
    ) -> Result<RestoredCheckpoint> {
        let (body, checksum) = head
            .split_last_chunk::<8>()
            .ok_or(Error::InvalidCheckpoint)?;
        if crc64(body) != u64::from_le_bytes(*checksum) {
            return Err(Error::InvalidCheckpoint);
        }
        let mut reader = Decoder(body.strip_prefix(MAGIC).ok_or(Error::InvalidCheckpoint)?);
        let mut image = Vec::new();
        let mut tracker = RecordTracker {
            selected_generation: Some(0),
            ..Default::default()
        };
        for section in RecordSection::ALL {
            let len = usize::try_from(reader.u64()?).map_err(|_| Error::InvalidCheckpoint)?;
            image.extend_from_slice(reader.take(len)?);
            let expected = Totals {
                rows: reader.u64()?,
                keys: reader.u64()?,
                sum: reader.u64()?,
            };
            let deferred = paged && section.paged();
            put_number(&mut image, if deferred { 0 } else { expected.rows });
            let total = &mut tracker.totals[section as usize - 1];
            let mut previous = None;
            for _ in 0..expected.keys {
                let (name, value) = entries.next().ok_or(Error::InvalidCheckpoint)?;
                let key = if deferred {
                    let page = name.get(1..).and_then(|b| b.try_into().ok()).ok_or(Error::InvalidCheckpoint)?;
                    (section, u64::from_be_bytes(page))
                } else { section.key(&value)? };
                if previous.is_some_and(|p| p >= key) || encode_key(key) != name {
                    return Err(Error::InvalidCheckpoint);
                }
                previous = Some(key);
                let digest = if deferred {
                    if value.len() != 16 { return Err(Error::InvalidCheckpoint); }
                    let rows = u64::from_le_bytes(value[..8].try_into().unwrap());
                    if !(1..=1<<PAGE_BITS).contains(&rows) || key.1 > u64::MAX >> PAGE_BITS {
                        return Err(Error::InvalidCheckpoint);
                    }
                    Digest { rows, hash: u64::from_le_bytes(value[8..].try_into().unwrap()) }
                } else { Digest {
                    rows: section.rows(&value)?,
                    hash: crc64(&value),
                }};
                tracker.selected.insert(key, digest);
                total.add(digest);
                if !deferred { image.extend(value); }
            }
            if *total != expected {
                return Err(Error::InvalidCheckpoint);
            }
        }
        if entries.next().is_some() {
            return Err(Error::InvalidCheckpoint);
        }
        image.extend_from_slice(reader.0);
        let checksum = crc64(&image);
        put_number(&mut image, checksum);
        Checkpoint::inspect_position(&image)?;
        Ok(RestoredCheckpoint { image, tracker })
    }
}
