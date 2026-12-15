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
use std::ops::Bound;

use crate::kv::{Cursor, Range};

use super::{metadata::Key, Error, TabletStore};
use transaction::{CheckpointDirectory, CheckpointRecords};

// The header and all record mutations are published by one metadata transaction.
const HEAD: &[u8] = &[super::metadata::Key::Recovery as u8];
const CHUNK_BYTES: usize = 128 * 1024;

fn record_range() -> Range {
    let mut range = Range::prefix(HEAD);
    range.start = Bound::Excluded(HEAD.to_vec());
    range
}

fn page_key(name: &[u8]) -> Vec<u8> {
    [&[Key::CheckpointPage as u8], name].concat()
}

impl TabletStore {
    pub(crate) fn checkpoint_source(&self) -> transaction::PageSource {
        let store = self.store.downgrade();
        std::sync::Arc::new(move |name| {
            store
                .upgrade()
                .ok_or(transaction::Error::InvalidCheckpoint)?
                .snapshot()
                .and_then(|s| s.get(&page_key(name)))
                .map_err(|_| transaction::Error::InvalidCheckpoint)?
                .ok_or(transaction::Error::InvalidCheckpoint)
        })
    }

    /// Full export materializes the selected pages. Normal restart only
    /// needs their descriptors.
    pub fn recovery_records(&self) -> Result<Option<RecoveryRecords>, Error> {
        let snapshot = self.store.snapshot()?;
        let Some(mut records) = Self::directory(&snapshot)? else {
            return Ok(None);
        };
        for (name, value) in &mut records.entries {
            if CheckpointRecords::is_page(name) {
                *value = snapshot.get(&page_key(name))?.ok_or(Error::Corrupt)?;
            }
        }
        Ok(Some(RecoveryRecords { head: records.head, entries: records.entries }))
    }

    pub(crate) fn recovery_directory(&self) -> Result<Option<CheckpointDirectory>, Error> {
        Self::directory(&self.store.snapshot()?)
    }

    fn directory(snapshot: &crate::kv::Snapshot) -> Result<Option<CheckpointDirectory>, Error> {
        let Some(head) = snapshot.get(HEAD)? else {
            return Ok(None);
        };
        let mut entries = BTreeMap::<Vec<u8>, Vec<u8>>::new();
        for entry in snapshot.scan(record_range())? {
            let (key, bytes) = entry?;
            let (name, index) = key
                .get(HEAD.len()..)
                .and_then(|k| k.split_last_chunk::<8>())
                .ok_or(Error::Corrupt)?;
            let value = entries.entry(name.to_vec()).or_default();
            if bytes.len() > CHUNK_BYTES
                || value.len() % CHUNK_BYTES != 0
                || u64::from_be_bytes(*index) != (value.len() / CHUNK_BYTES) as u64
            {
                return Err(Error::Corrupt);
            }
            value.extend(bytes);
        }
        Ok(Some(CheckpointDirectory { head, entries }))
    }

    pub(crate) fn publish_checkpoint_records(&self, records: &CheckpointRecords) -> Result<(), Error> {
        let _publisher = self.recovery_publisher.lock().map_err(|_| Error::Corrupt)?;
        let snapshot = self.store.snapshot()?;
        let head = snapshot.get(HEAD)?;
        let descriptors: Vec<_> = records.page_descriptors().collect();
        let inline = records
            .entries()
            .filter(|(name, _)| !CheckpointRecords::is_page(name));
        let mut changes = wanted_chunks(
            inline.chain(
                descriptors
                    .iter()
                    .map(|(k, v)| (k.as_slice(), v.as_slice())),
            ),
        )?;
        let pages = records
            .entries()
            .filter(|(k, _)| CheckpointRecords::is_page(k));
        let mut values: Changes<'_> = pages.map(|(k, v)| (page_key(k), Some(v))).collect();
        if records.is_delta() {
            if head.is_none() {
                return Err(Error::Corrupt);
            }
            for name in records
                .removed_keys()
                .filter(|k| CheckpointRecords::is_page(k))
            {
                values.insert(page_key(name), None);
            }
            let keys = records
                .removed_keys()
                .chain(records.entries().map(|(key, _)| key));
            for range in changed_ranges(keys) {
                reconcile(&mut changes, snapshot.scan(range)?)?;
            }
        } else {
            reconcile(&mut changes, snapshot.scan(record_range())?)?;
            reconcile(&mut values, snapshot.scan(Key::CheckpointPage.range())?)?;
        }
        drop(snapshot);
        self.tables.commit_checkpoint(records, |txn| {
            for (key, value) in changes.into_iter().chain(values) {
                match value {
                    Some(bytes) => txn.put(&key, bytes)?,
                    None => {
                        txn.erase(&key)?;
                    }
                }
            }
            if head.as_deref() != Some(records.head()) {
                txn.put(HEAD, records.head())?;
            }
            Ok(())
        })?;
        Ok(())
    }
}

type Changes<'a> = BTreeMap<Vec<u8>, Option<&'a [u8]>>;

fn wanted_chunks<'a>(
    entries: impl Iterator<Item = (&'a [u8], &'a [u8])>,
) -> Result<Changes<'a>, Error> {
    let mut changes = BTreeMap::new();
    for (name, value) in entries {
        for index in 0..value.len().div_ceil(CHUNK_BYTES).max(1) {
            let key = [HEAD, name, &(index as u64).to_be_bytes()].concat();
            let start = index * CHUNK_BYTES;
            let part = &value[start..value.len().min(start + CHUNK_BYTES)];
            if changes.insert(key, Some(part)).is_some() {
                return Err(Error::Corrupt);
            }
        }
    }
    Ok(changes)
}

// A cursor covers every chunk of each changed record. Only join touching
// prefix ranges. Crossing a gap would treat an unchanged record as deleted.
fn changed_ranges<'a>(
    keys: impl Iterator<Item = &'a [u8]> + 'a,
) -> impl Iterator<Item = Range> + 'a {
    let mut ranges = keys
        .map(|key| Range::prefix(&[HEAD, key].concat()))
        .peekable();
    std::iter::from_fn(move || {
        let mut current = ranges.next()?;
        while let Some(next) = ranges.next_if(|next| {
            matches!((&current.end, &next.start),
                (Bound::Excluded(end), Bound::Included(start)) if end == start)
        }) {
            current.end = next.end;
        }
        Some(current)
    })
}

fn reconcile(changes: &mut Changes<'_>, cursor: Cursor<'_>) -> Result<(), Error> {
    use std::collections::btree_map::Entry;
    for entry in cursor {
        let (key, bytes) = entry?;
        match changes.entry(key) {
            Entry::Occupied(slot) if *slot.get() == Some(bytes.as_slice()) => {
                slot.remove();
            }
            Entry::Vacant(slot) => {
                slot.insert(None);
            }
            _ => {}
        }
    }
    Ok(())
}

pub(crate) struct RecoveryRecords {
    pub head: Vec<u8>,
    pub entries: BTreeMap<Vec<u8>, Vec<u8>>,
}
