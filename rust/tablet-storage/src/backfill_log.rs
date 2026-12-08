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

use std::collections::BTreeMap;
use std::num::NonZeroU64;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;

use transaction::{
    EffectKind, Engine, SnapshotId, StorageEffect, TabletId,
    TabletPublication,
};

use crate::{Backfill, Error, TabletStore, point_range};

const HEADER_SIZE: usize = 32;
const MAX_BYTES: usize = 3 * 1024 * 1024;
const BATCH_BYTES: usize = 512 * 1024;

/// The identity of one scan of a held snapshot into an index tablet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BackfillAttempt {
    pub tablet: TabletId,
    pub source: SnapshotId,
    pub base_version: NonZeroU64,
    pub attempt: NonZeroU64,
}

impl BackfillAttempt {
    pub fn begin_effect(self) -> StorageEffect<Vec<u8>> {
        StorageEffect { kind: EffectKind::StageTabletBackfill, payload: self.encode().to_vec() }
    }

    /// Encode a nonempty, bounded batch of distinct keys in tablet order.
    #[cfg(test)]
    pub fn rows_effect<'a>(
        self,
        rows: impl IntoIterator<Item = (&'a [u8], &'a [u8])>,
    ) -> Result<StorageEffect<Vec<u8>>, Error> {
        let mut payload = self.encode().to_vec();
        let mut previous = &[][..];
        for (key, value) in rows {
            if key <= previous
                || !valid_lengths(key, value)
                || payload.len().saturating_add(8).saturating_add(key.len()).saturating_add(value.len())
                    > MAX_BYTES
            {
                return Err(Error::InvalidExport);
            }
            encode_row(&mut payload, key, value);
            previous = key;
        }
        if payload.len() == HEADER_SIZE {
            return Err(Error::InvalidExport);
        }
        Ok(StorageEffect { kind: EffectKind::StageTabletBackfill, payload })
    }

    /// Record one applied boundary after all snapshot rows have been staged.
    #[cfg(test)]
    pub fn finish_effect(self, engine: &Engine, deadline: Instant) -> Result<StorageEffect<Vec<u8>>, Error> {
        finish_effect(engine, [self].into_iter(), deadline)
    }

    pub(crate) fn encode(self) -> [u8; HEADER_SIZE] {
        let mut bytes = [0; HEADER_SIZE];
        bytes[..8].copy_from_slice(&self.tablet.0.to_be_bytes());
        bytes[8..16].copy_from_slice(&self.source.0.get().to_be_bytes());
        bytes[16..24].copy_from_slice(&self.base_version.get().to_be_bytes());
        bytes[24..].copy_from_slice(&self.attempt.get().to_be_bytes());
        bytes
    }

    pub(crate) fn decode(payload: &[u8]) -> Result<(Self, &[u8]), Error> {
        if payload.len() > MAX_BYTES {
            return Err(Error::InvalidExport);
        }
        let (header, rows) = payload.split_at_checked(HEADER_SIZE).ok_or(Error::InvalidExport)?;
        let tablet = TabletId(u64::from_be_bytes(header[..8].try_into().unwrap()));
        if tablet.0 == 0 {
            return Err(Error::InvalidTablet);
        }
        let nonzero = |bytes: &[u8]| {
            NonZeroU64::new(u64::from_be_bytes(bytes.try_into().unwrap())).ok_or(Error::InvalidExport)
        };
        Ok((Self {
            tablet,
            source: SnapshotId(nonzero(&header[8..16])?),
            base_version: nonzero(&header[16..24])?,
            attempt: nonzero(&header[24..])?,
        }, rows))
    }
}

fn finish_effect(
    engine: &Engine,
    attempts: impl ExactSizeIterator<Item = BackfillAttempt>,
    deadline: Instant,
) -> Result<StorageEffect<Vec<u8>>, Error> {
    if attempts.len() == 0 || attempts.len() > (MAX_BYTES - 16) / HEADER_SIZE {
        return Err(Error::InvalidExport);
    }
    let mut payload = Vec::with_capacity(attempts.len() * HEADER_SIZE + 16);
    let mut minimum = 0;
    for attempt in attempts {
        minimum = minimum.max(attempt.base_version.get());
        payload.extend_from_slice(&attempt.encode());
    }
    let position = engine.wait_for_applied_wal_position(minimum, deadline).map_err(Error::Transaction)?;
    if position.prev_scn < minimum || position.curr_lsn == 0 {
        return Err(Error::InvalidExport);
    }
    payload.extend_from_slice(&position.prev_scn.to_be_bytes());
    payload.extend_from_slice(&position.curr_lsn.to_be_bytes());
    Ok(StorageEffect { kind: EffectKind::FinishTabletBackfill, payload })
}

/// One writer per destination tablet. It sorts each bounded batch before
/// sending it through the transaction effect protocol.
pub(crate) struct BackfillWriter {
    store: Arc<TabletStore>,
    engine: Arc<Engine>,
    attempt: BackfillAttempt,
    deadline: Instant,
    rows: BTreeMap<Vec<u8>, Vec<u8>>,
    bytes: usize,
    largest_staged_key: Vec<u8>,
    failed: bool,
}

/// A set of index tablets populated by one group of scan workers.
pub struct BackfillBuild {
    writers: BTreeMap<TabletId, Mutex<Option<BackfillWriter>>>,
    remaining: AtomicUsize,
}

#[derive(Clone, Copy)]
pub struct BackfillSource {
    pub snapshot: SnapshotId,
    pub version: NonZeroU64,
    pub execution: NonZeroU64,
}

impl BackfillBuild {
    pub fn contains(&self, tablet: TabletId) -> bool {
        self.writers.contains_key(&tablet)
    }

    fn writer(&self, tablet: TabletId) -> Result<MutexGuard<'_, Option<BackfillWriter>>, Error> {
        self.writers.get(&tablet).ok_or(Error::InvalidTablet)?
            .lock().map_err(|_| kv::Error::Poisoned.into())
    }

    pub fn append<'a>(
        &self,
        tablet: TabletId,
        rows: impl IntoIterator<Item = (&'a [u8], &'a [u8])>,
    ) -> Result<(), Error> {
        if let Some(writer) = self.writer(tablet)?.as_mut() {
            for (key, value) in rows {
                writer.append(key, value)?;
            }
        }
        Ok(())
    }

    pub fn flush(&self, tablet: TabletId) -> Result<(), Error> {
        if let Some(writer) = self.writer(tablet)?.as_mut() {
            writer.flush()?;
        }
        Ok(())
    }

    /// Each worker calls this once after its input and all its writers succeed.
    /// Dropping a build with an unfinished worker leaves the staged rows unpublished.
    pub fn worker_finished(&self) -> Result<(), Error> {
        let remaining = self.remaining.try_update(Ordering::AcqRel, Ordering::Acquire,
            |remaining| remaining.checked_sub(1)).map_err(|_| Error::InvalidExport)?;
        if remaining == 1 {
            let mut writers = Vec::new();
            for slot in self.writers.values() {
                if let Some(writer) = slot.lock().map_err(|_| kv::Error::Poisoned)?.take() {
                    writers.push(writer);
                }
            }
            for writer in &mut writers {
                writer.flush()?;
            }
            if let Some(first) = writers.first() {
                first.commit_effect(finish_effect(
                    &first.engine, writers.iter().map(|writer| writer.attempt), first.deadline,
                )?)?;
            }
        }
        Ok(())
    }
}

impl TabletStore {
    pub fn start_backfill(
        self: &Arc<Self>,
        engine: &Arc<Engine>,
        tablets: impl IntoIterator<Item = TabletId>,
        source: BackfillSource,
        workers: usize,
        deadline: Instant,
    ) -> Result<BackfillBuild, Error> {
        if workers == 0 {
            return Err(Error::InvalidExport);
        }
        let mut writers = BTreeMap::new();
        for tablet in tablets {
            if writers.contains_key(&tablet) {
                return Err(Error::InvalidTablet);
            }
            let writer = self.start_backfill_writer(engine, tablet, source, deadline)?;
            writers.insert(tablet, Mutex::new(writer));
        }
        if writers.is_empty() {
            return Err(Error::InvalidTablet);
        }
        Ok(BackfillBuild { writers, remaining: AtomicUsize::new(workers) })
    }

    pub(crate) fn start_backfill_writer(
        self: &Arc<Self>,
        engine: &Arc<Engine>,
        tablet: TabletId,
        source: BackfillSource,
        deadline: Instant,
    ) -> Result<Option<BackfillWriter>, Error> {
        let BackfillSource { snapshot: source, version: base_version, execution } = source;
        let mut writers = self.backfill_writers.lock().map_err(|_| kv::Error::Poisoned)?;
        if writers.contains(&tablet) {
            return Err(kv::Error::Busy.into());
        }
        let root = self.pin(tablet)?;
        let state = root.backfill.ok_or(Error::StaleRoot)?;
        if state.source().is_some_and(|held| held != source)
            || root.attempt.is_some_and(|current| current.attempt >= execution)
        {
            return Err(Error::StaleRoot);
        }
        if let Backfill::Published { version, .. } = state {
            return if version == base_version { Ok(None) } else { Err(Error::StaleRoot) };
        }
        let snapshot = engine.open_held_snapshot(source).map_err(Error::Transaction)?
            .ok_or(Error::Transaction(transaction::Error::SnapshotExpired))?;
        if snapshot.version() != base_version.get() {
            return Err(Error::InvalidExport);
        }
        let attempt = BackfillAttempt { tablet, source, base_version, attempt: execution };
        writers.insert(tablet);
        drop(writers);
        let writer = BackfillWriter {
            store: Arc::clone(self),
            engine: Arc::clone(engine),
            deadline,
            attempt,
            rows: BTreeMap::new(),
            bytes: HEADER_SIZE,
            largest_staged_key: Vec::new(),
            failed: false,
        };
        writer.commit_effect(attempt.begin_effect())?;
        Ok(Some(writer))
    }
}

impl BackfillWriter {
    pub fn append(&mut self, key: &[u8], value: &[u8]) -> Result<(), Error> {
        if self.failed {
            return Err(Error::InvalidExport);
        }
        let result = self.append_row(key, value);
        self.failed = result.is_err();
        result
    }

    fn append_row(&mut self, key: &[u8], value: &[u8]) -> Result<(), Error> {
        if key.is_empty() || !valid_lengths(key, value) {
            return Err(Error::InvalidExport);
        }
        if self.rows.contains_key(key) {
            return Err(duplicate_key());
        }
        let length = 8 + key.len() + value.len();
        if HEADER_SIZE + length > MAX_BYTES {
            return Err(Error::InvalidExport);
        }
        if self.bytes + length > BATCH_BYTES {
            self.flush_pending()?;
        }
        self.rows.insert(key.to_vec(), value.to_vec());
        self.bytes += length;
        Ok(())
    }

    /// Publish the root after every accepted row is durable.
    #[cfg(test)]
    pub fn finish(mut self) -> Result<(), Error> {
        self.flush()?;
        self.commit_effect(finish_effect(&self.engine, [self.attempt].into_iter(), self.deadline)?)
    }

    /// Persist buffered rows so a caller can move to another tablet.
    pub fn flush(&mut self) -> Result<(), Error> {
        if self.failed {
            return Err(Error::InvalidExport);
        }
        let result = self.flush_pending();
        self.failed = result.is_err();
        result
    }

    fn flush_pending(&mut self) -> Result<(), Error> {
        let Some((first, _)) = self.rows.first_key_value() else {
            return Ok(());
        };
        if first <= &self.largest_staged_key {
            // One writer owns the attempt, so another batch cannot be staged
            // between these checks and its WAL commit.
            let snapshot = self.store.store.snapshot()?;
            for key in self.rows.keys().take_while(|key| *key <= &self.largest_staged_key) {
                if snapshot.scan(point_range(self.attempt.tablet, key, self.attempt.base_version.get()))?
                    .next_key().transpose()?.is_some()
                {
                    return Err(duplicate_key());
                }
            }
        }
        let mut payload = Vec::with_capacity(self.bytes);
        payload.extend_from_slice(&self.attempt.encode());
        let rows = std::mem::take(&mut self.rows);
        self.bytes = HEADER_SIZE;
        for (key, value) in rows {
            encode_row(&mut payload, &key, &value);
            if key > self.largest_staged_key {
                self.largest_staged_key = key;
            }
        }
        self.commit_effect(StorageEffect { kind: EffectKind::StageTabletBackfill, payload })
    }

    fn commit_effect(&self, effect: StorageEffect<Vec<u8>>) -> Result<(), Error> {
        self.store.commit_storage_effect(&self.engine, self.deadline,
            StorageEffect { kind: effect.kind, payload: &effect.payload }, |commit| {
                if effect.kind == EffectKind::StageTabletBackfill {
                    self.store.apply_backfill_record(&effect.payload, commit.version())
                } else {
                    self.store.apply_backfill_finish(&effect.payload, commit.version(), commit.lsn(),
                        |tablet, lower, through| commit.stream_source_rows(tablet, lower, through))
                }
            })
    }
}

fn duplicate_key() -> Error {
    Error::Transaction(transaction::Error::DuplicateKey { row: 0 })
}

impl Drop for BackfillWriter {
    fn drop(&mut self) {
        self.store.backfill_writers.lock().unwrap().remove(&self.attempt.tablet);
    }
}

fn encode_row(payload: &mut Vec<u8>, key: &[u8], value: &[u8]) {
    payload.extend_from_slice(&(key.len() as u32).to_be_bytes());
    payload.extend_from_slice(&(value.len() as u32).to_be_bytes());
    payload.extend_from_slice(key);
    payload.extend_from_slice(value);
}

pub(crate) fn decode_finish(
    payload: &[u8], commit_version: u64, commit_lsn: u64,
) -> Result<Vec<(BackfillAttempt, TabletPublication)>, Error> {
    let (headers, coverage) = payload.split_last_chunk::<16>().ok_or(Error::InvalidExport)?;
    let through = u64::from_be_bytes(coverage[..8].try_into().unwrap());
    let replay_lsn = u64::from_be_bytes(coverage[8..].try_into().unwrap());
    if headers.is_empty() || headers.len() % HEADER_SIZE != 0 || payload.len() > MAX_BYTES
        || through >= commit_version || replay_lsn == 0 || replay_lsn > commit_lsn
    {
        return Err(Error::InvalidExport);
    }
    let mut group = Vec::with_capacity(headers.len() / HEADER_SIZE);
    for header in headers.chunks_exact(HEADER_SIZE) {
        let (attempt, _) = BackfillAttempt::decode(header)?;
        if through < attempt.base_version.get()
            || group.last().is_some_and(|(previous, _): &(BackfillAttempt, TabletPublication)| {
                previous.tablet >= attempt.tablet || previous.source != attempt.source
                    || previous.base_version != attempt.base_version || previous.attempt != attempt.attempt
            })
        {
            return Err(Error::InvalidExport);
        }
        group.push((attempt, TabletPublication { tablet: attempt.tablet, from_exclusive: 0, through, replay_lsn }));
    }
    Ok(group)
}

pub(crate) fn decode_rows(mut payload: &[u8]) -> Result<Vec<(&[u8], &[u8])>, Error> {
    let mut previous = &[][..];
    let mut rows = Vec::new();
    while !payload.is_empty() {
        let (lengths, tail) = payload.split_at_checked(8).ok_or(Error::InvalidExport)?;
        let key_len = u32::from_be_bytes(lengths[..4].try_into().unwrap()) as usize;
        let value_len = u32::from_be_bytes(lengths[4..].try_into().unwrap()) as usize;
        let (key, tail) = tail.split_at_checked(key_len).ok_or(Error::InvalidExport)?;
        let (value, rest) = tail.split_at_checked(value_len).ok_or(Error::InvalidExport)?;
        if key <= previous || !valid_lengths(key, value) {
            return Err(Error::InvalidExport);
        }
        rows.push((key, value));
        previous = key;
        payload = rest;
    }
    Ok(rows)
}

fn valid_lengths(key: &[u8], value: &[u8]) -> bool {
    // Tablet prefix, separator, and version take 19 bytes. Zero bytes in
    // the logical key take two bytes in the physical key.
    key.len() <= kv::MAX_KEY_SIZE - 19
        && key.len() + key.iter().filter(|&&byte| byte == 0).count() <= kv::MAX_KEY_SIZE - 19
        && value.len() < kv::MAX_VALUE_SIZE
}
