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

use std::{collections::BTreeMap, ops::Range};

use super::{Checkpoint, Decoder, FrozenCheckpoint, OBJECT_LOCK_SIZE, TabletPublication, put_number};
use crate::{Error, Result, TxId};
use wal::crc64;

const MAGIC: &[u8; 8] = b"TXREC002";

#[derive(Clone, Copy, PartialEq, Eq)]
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

impl RecordSection {
    const ALL: [Self; 9] = [
        Self::Transaction, Self::DiscardedVersion, Self::RetiredTablet,
        Self::WriteSchema, Self::Snapshot, Self::WriteReservation, Self::ObjectLock,
        Self::PhysicalDependency, Self::LiveTablet,
    ];

    // Keys follow the transaction directory's logical sort order. The portable
    // checkpoint codec uses little-endian integers inside its values.
    fn key(self, encoded: &[u8]) -> Option<Vec<u8>> {
        let mut key = vec![self as u8];
        if self == Self::ObjectLock {
            let lock = super::ObjectLock::decode(encoded.get(..OBJECT_LOCK_SIZE)?.try_into().ok()?)?;
            key.push(lock.object.kind as u8);
            key.extend(lock.object.id.get().to_be_bytes());
            key.push(lock.owner.category);
            key.extend(lock.owner.id.to_be_bytes());
            key.push(lock.mode as u8);
        } else {
            let id = u64::from_le_bytes(encoded.get(..8)?.try_into().ok()?);
            key.extend(id.to_be_bytes());
        }
        Some(key)
    }
}

/// Per-engine publication state. Recording a durable change touches only its TxId.
/// A failed or overlapping capture never consumes the dirty marker.
#[derive(Default)]
pub(crate) struct RecordTracker {
    epoch: u64,
    selected_generation: Option<u64>,
    selected_hashes: BTreeMap<TxId, u64>,
    selected_sum: u64,
    dirty: BTreeMap<TxId, u64>,
}

pub(crate) struct TransactionCut {
    base: Option<u64>,
    old_hashes: BTreeMap<TxId, Option<u64>>,
    count: usize,
    sum: u64,
}

impl TransactionCut {
    pub(super) fn is_delta(&self) -> bool { self.base.is_some() }
    pub(super) fn changed_ids(&self) -> impl Iterator<Item = &TxId> { self.old_hashes.keys() }
}

impl RecordTracker {
    pub(crate) fn has_changes(&self) -> bool { !self.dirty.is_empty() }

    pub(crate) fn mark(&mut self, id: TxId) {
        if self.epoch != 0 {
            self.dirty.insert(id, self.epoch);
        }
    }

    pub(crate) fn capture(&mut self, generation: u64) -> TransactionCut {
        self.epoch = generation;
        TransactionCut {
            base: self.selected_generation,
            old_hashes: self.dirty.keys().map(|id| (*id, self.selected_hashes.get(id).copied())).collect(),
            count: self.selected_hashes.len(),
            sum: self.selected_sum,
        }
    }

    pub(crate) fn acknowledge(&mut self, records: &CheckpointRecords) -> Result<()> {
        let generation = records.checkpoint.generation;
        if self.selected_generation == Some(generation) { return Ok(()); }
        if records.base != self.selected_generation {
            return Err(Error::InvalidCheckpoint);
        }
        for &(id, hash) in &records.hash_updates {
            if let Some(hash) = hash { self.selected_hashes.insert(id, hash); }
            else { self.selected_hashes.remove(&id); }
        }
        self.selected_sum = records.tx_sum;
        self.selected_generation = Some(generation);
        self.dirty.retain(|_, epoch| *epoch >= generation);
        Ok(())
    }
}

/// A row-free checkpoint, partitioned by durable object identity for publication
/// in one storage snapshot. The head binds the exact selected set and contains
/// only fixed-size recovery metadata. Values use the transaction checkpoint codec.
pub struct CheckpointRecords {
    checkpoint: Checkpoint,
    head: Vec<u8>,
    entries: Vec<(Vec<u8>, Range<usize>)>,
    base: Option<u64>,
    removed_keys: Vec<Vec<u8>>,
    hash_updates: Vec<(TxId, Option<u64>)>,
    tx_sum: u64,
}

impl FrozenCheckpoint {
    pub(crate) fn into_records(mut self) -> CheckpointRecords {
        let cut = self.transactions_cut.take().expect("native checkpoint has a transaction cut");
        let mut spans = Vec::new();
        let checkpoint = Checkpoint::encode(self, |section, span| spans.push((section, span)));
        let image = checkpoint.bytes();
        let mut head = MAGIC.to_vec();
        let mut entries = Vec::with_capacity(spans.len());
        let mut old_hashes = cut.old_hashes;
        let mut tx_count = cut.count;
        let mut tx_sum = cut.sum;
        let mut other_sum = 0u64;
        let mut hash_updates = Vec::new();
        let mut removed_keys = Vec::new();
        for (_, span) in spans.iter().take_while(|(section, _)| *section == RecordSection::Transaction) {
            let value = &image[span.clone()];
            let id = TxId(u64::from_le_bytes(value[..8].try_into().unwrap()));
            let hash = crc64(value);
            match old_hashes.remove(&id).flatten() {
                Some(old) => tx_sum = tx_sum.wrapping_sub(old),
                None => tx_count += 1,
            }
            tx_sum = tx_sum.wrapping_add(hash);
            hash_updates.push((id, Some(hash)));
        }
        for (id, old) in old_hashes {
            if let Some(old) = old {
                tx_sum = tx_sum.wrapping_sub(old);
                tx_count -= 1;
                let mut key = vec![RecordSection::Transaction as u8];
                key.extend(id.0.to_be_bytes());
                removed_keys.push(key);
                hash_updates.push((id, None));
            }
        }
        let mut cursor = 0;
        let mut remaining = spans.as_slice();
        for section in RecordSection::ALL {
            let count = remaining.partition_point(|(kind, _)| *kind == section);
            let (group, rest) = remaining.split_at(count);
            remaining = rest;
            if section == RecordSection::Transaction {
                // Magic, WAL boundary, latest version and the TxId reservation.
                const TX_COUNT_OFFSET: usize = 8 * 8;
                let end = TX_COUNT_OFFSET + 8;
                put_number(&mut head, end as u64);
                head.extend_from_slice(&image[..TX_COUNT_OFFSET]);
                put_number(&mut head, tx_count as u64);
                put_number(&mut head, tx_count as u64);
                cursor = end;
            } else {
                let start = group.first().map_or(cursor, |(_, span)| span.start);
                put_number(&mut head, (start - cursor) as u64);
                head.extend_from_slice(&image[cursor..start]);
                put_number(&mut head, count as u64);
            }
            for (_, span) in group {
                let value = &image[span.clone()];
                let key = section.key(value).expect("encoded checkpoint record");
                if section != RecordSection::Transaction {
                    other_sum = other_sum.wrapping_add(crc64(value));
                }
                entries.push((key, span.clone()));
                cursor = span.end;
            }
        }
        head.extend_from_slice(&image[cursor..image.len() - 8]);
        put_number(&mut head, tx_sum);
        put_number(&mut head, other_sum);
        let checksum = crc64(&head);
        put_number(&mut head, checksum);
        CheckpointRecords { checkpoint, head, entries, base: cut.base, removed_keys, hash_updates, tx_sum }
    }
}

impl CheckpointRecords {
    pub(crate) fn checkpoint(&self) -> &Checkpoint {
        &self.checkpoint
    }

    pub fn replay_lsn(&self) -> u64 {
        self.checkpoint.replay_lsn()
    }

    pub fn replay_scn(&self) -> u64 {
        self.checkpoint.replay_scn()
    }

    pub fn required_publications(&self) -> &[TabletPublication] {
        self.checkpoint.required_publications()
    }

    pub fn head(&self) -> &[u8] {
        &self.head
    }

    pub fn is_transaction_delta(&self) -> bool { self.base.is_some() }

    pub fn after_transactions_prefix() -> &'static [u8] {
        &[RecordSection::DiscardedVersion as u8]
    }

    pub fn is_transaction_key(key: &[u8]) -> bool { key.first() == Some(&(RecordSection::Transaction as u8)) }

    pub fn removed_transaction_keys(&self) -> impl Iterator<Item = &[u8]> {
        self.removed_keys.iter().map(Vec::as_slice)
    }

    /// Ordered updates at the head's cutoff. Retain unmentioned transaction
    /// keys for a delta. Non-transaction sections always describe their full set.
    pub fn entries(&self) -> impl ExactSizeIterator<Item = (&[u8], &[u8])> {
        self.entries.iter().map(|(key, span)| (key.as_slice(), &self.checkpoint.image[span.clone()]))
    }

    /// Rebuild the portable recovery image from a selected KV snapshot. The
    /// storage owner must provide its entries in ascending binary key order.
    pub fn restore_image(head: &[u8], entries: impl IntoIterator<Item = (Vec<u8>, Vec<u8>)>) -> Result<Vec<u8>> {
        Self::restore(head, entries.into_iter()).map_err(|_| Error::InvalidCheckpoint)
    }

    fn restore(head: &[u8], mut entries: impl Iterator<Item = (Vec<u8>, Vec<u8>)>) -> Result<Vec<u8>> {
        let (body, checksum) = head.split_last_chunk::<8>().ok_or(Error::InvalidCheckpoint)?;
        if crc64(body) != u64::from_le_bytes(*checksum) { return Err(Error::InvalidCheckpoint); }
        let (body, sums) = body.split_last_chunk::<16>().ok_or(Error::InvalidCheckpoint)?;
        let mut reader = Decoder(body.strip_prefix(MAGIC).ok_or(Error::InvalidCheckpoint)?);
        let mut tx_sum = 0u64;
        let mut other_sum = 0u64;
        let mut image = Vec::new();
        for section in RecordSection::ALL {
            let len = usize::try_from(reader.u64()?).map_err(|_| Error::InvalidCheckpoint)?;
            image.extend_from_slice(reader.take(len)?);
            let mut previous_key = None;
            for _ in 0..reader.u64()? {
                let (key, value) = entries.next().ok_or(Error::InvalidCheckpoint)?;
                if previous_key.as_ref().is_some_and(|previous| previous >= &key)
                    || section.key(&value).as_ref() != Some(&key)
                {
                    return Err(Error::InvalidCheckpoint);
                }
                let sum = if section == RecordSection::Transaction { &mut tx_sum } else { &mut other_sum };
                *sum = sum.wrapping_add(crc64(&value));
                image.extend(value);
                previous_key = Some(key);
            }
        }
        if entries.next().is_some() {
            return Err(Error::InvalidCheckpoint);
        }
        if sums[..8] != tx_sum.to_le_bytes() || sums[8..] != other_sum.to_le_bytes() {
            return Err(Error::InvalidCheckpoint);
        }
        image.extend_from_slice(reader.0);
        let checksum = crc64(&image);
        put_number(&mut image, checksum);
        Checkpoint::inspect_position(&image)?;
        Ok(image)
    }
}
