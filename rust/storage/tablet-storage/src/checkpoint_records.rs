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

use storage_metadata::{Cursor, Range};

use crate::{Error, TabletStore};
use transaction::CheckpointRecords;

// The header and all record mutations are published by one metadata transaction.
const HEAD: &[u8] = &[crate::metadata::Key::Recovery as u8];
const CHUNK_BYTES: usize = 128 * 1024;

fn record_range() -> Range {
    let mut range = Range::prefix(HEAD);
    range.start = Bound::Excluded(HEAD.to_vec());
    range
}

impl TabletStore {
    pub fn recovery_records(&self) -> Result<Option<RecoveryRecords>, Error> {
        let snapshot = self.store.snapshot()?;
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
        Ok(Some(RecoveryRecords { head, entries }))
    }

    pub fn publish_checkpoint_records(&self, records: &CheckpointRecords) -> Result<(), Error> {
        let _publisher = self.recovery_publisher.lock().map_err(|_| Error::Corrupt)?;
        let snapshot = self.store.snapshot()?;
        let head = snapshot.get(HEAD)?;
        let mut changes = wanted_chunks(records.entries())?;
        if records.is_transaction_delta() {
            if head.is_none() {
                return Err(Error::Corrupt);
            }
            let mut metadata = record_range();
            metadata.start =
                Bound::Included([HEAD, CheckpointRecords::after_transactions_prefix()].concat());
            reconcile(&mut changes, snapshot.scan(metadata)?)?;
            for key in records.removed_transaction_keys().chain(
                records
                    .entries()
                    .map(|(key, _)| key)
                    .filter(|key| CheckpointRecords::is_transaction_key(key)),
            ) {
                reconcile(
                    &mut changes,
                    snapshot.scan(Range::prefix(&[HEAD, key].concat()))?,
                )?;
            }
        } else {
            reconcile(&mut changes, snapshot.scan(record_range())?)?;
        }
        drop(snapshot);
        let mut txn = self.store.begin()?;
        for (key, value) in changes {
            match value {
                Some(bytes) => txn.put(&key, bytes)?,
                None => {
                    txn.delete(&key)?;
                }
            }
        }
        if head.as_deref() != Some(records.head()) {
            txn.put(HEAD, records.head())?;
        }
        txn.commit()?;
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

pub struct RecoveryRecords {
    pub head: Vec<u8>,
    pub entries: BTreeMap<Vec<u8>, Vec<u8>>,
}
