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

use crate::{Error, TabletStore};
use transaction::CheckpointRecords;

// Snapshot selection and staging share a keyspace with the tablet manifests.
// HEAD selects one complete generation; the other slot can be updated in small batches.
const HEAD: &[u8] = &[crate::metadata::Key::Recovery as u8];
const CHUNK_BYTES: usize = 128 * 1024;

impl TabletStore {
    pub fn recovery_records(&self) -> Result<Option<RecoveryRecords>, Error> {
        let snapshot = self.store.snapshot()?;
        let Some(selection) = snapshot.get(HEAD)? else {
            return Ok(None);
        };
        let (&slot, head) = selection.split_first().ok_or(Error::Corrupt)?;
        if slot > 1 {
            return Err(Error::Corrupt);
        }
        let mut entries = BTreeMap::<Vec<u8>, Vec<u8>>::new();
        for entry in snapshot.scan(kv::Range::prefix(&[HEAD[0], slot]))? {
            let (key, bytes) = entry?;
            let (name, index) = key
                .get(2..)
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
        Ok(Some(RecoveryRecords {
            head: head.to_vec(),
            entries,
        }))
    }

    pub fn publish_checkpoint_records(&self, records: &CheckpointRecords) -> Result<(), Error> {
        let _publisher = self.recovery_publisher.lock().map_err(|_| Error::Corrupt)?;
        if !records.is_transaction_delta() {
            return self.stage_recovery_records(records.head(), records.entries());
        }
        match self.apply_checkpoint_delta(records) {
            Err(Error::Store(kv::Error::TransactionTooLarge)) => {
                let mut previous = self.recovery_records()?.ok_or(Error::Corrupt)?.entries;
                previous.retain(|key, _| CheckpointRecords::is_transaction_key(key));
                for key in records.removed_transaction_keys() {
                    previous.remove(key);
                }
                previous.extend(records.entries().map(|(k, v)| (k.to_vec(), v.to_vec())));
                self.stage_recovery_records(
                    records.head(),
                    previous.iter().map(|(k, v)| (k.as_slice(), v.as_slice())),
                )
            }
            result => result,
        }
    }

    fn apply_checkpoint_delta(&self, records: &CheckpointRecords) -> Result<(), Error> {
        let snapshot = self.store.snapshot()?;
        let selected = snapshot.get(HEAD)?.ok_or(Error::Corrupt)?;
        let slot = *selected
            .first()
            .filter(|&&s| s <= 1)
            .ok_or(Error::Corrupt)?;
        let prefix = [HEAD[0], slot];
        let mut changes = wanted_chunks(prefix, records.entries())?;
        // Transaction keys have a fixed width and form the first section.
        // Seek past that section, then reconcile the remaining metadata.
        let mut metadata = kv::Range::prefix(&prefix);
        metadata.start = std::ops::Bound::Included(
            [&prefix[..], CheckpointRecords::after_transactions_prefix()].concat(),
        );
        reconcile(&mut changes, snapshot.scan(metadata)?)?;
        for key in records.removed_transaction_keys().chain(
            records
                .entries()
                .map(|(key, _)| key)
                .filter(|key| CheckpointRecords::is_transaction_key(key)),
        ) {
            let range = kv::Range::prefix(&[&prefix[..], key].concat());
            reconcile(&mut changes, snapshot.scan(range)?)?;
        }
        let mut txn = self.store.begin()?;
        for (key, value) in changes {
            match value {
                Some(bytes) => txn.put(&key, bytes)?,
                None => {
                    txn.delete(&key)?;
                }
            }
        }
        if selected[1..] != *records.head() {
            txn.put(HEAD, &[&[slot], records.head()].concat())?;
        }
        txn.commit()?;
        Ok(())
    }

    fn stage_recovery_records<'a>(
        &self,
        head: &[u8],
        entries: impl Iterator<Item = (&'a [u8], &'a [u8])>,
    ) -> Result<(), Error> {
        let snapshot = self.store.snapshot()?;
        let slot = match snapshot.get(HEAD)?.as_deref() {
            None | Some([1, ..]) => 0,
            Some([0, ..]) => 1,
            _ => return Err(Error::Corrupt),
        };
        let prefix = [HEAD[0], slot];
        let mut wanted = wanted_chunks(prefix, entries)?;
        // Compare against the actual inactive slot, including a prior failed attempt.
        reconcile(&mut wanted, snapshot.scan(kv::Range::prefix(&prefix))?)?;
        let changes: Vec<_> = wanted.into_iter().collect();
        drop(snapshot);
        for batch in changes.chunks(16) {
            let mut txn = self.store.begin()?;
            for (key, value) in batch {
                match value {
                    Some(bytes) => txn.put(key, bytes)?,
                    None => {
                        txn.delete(key)?;
                    }
                }
            }
            txn.commit()?;
        }
        let mut txn = self.store.begin()?;
        txn.put(HEAD, &[&[slot], head].concat())?;
        txn.commit()?;
        Ok(())
    }
}

type Changes<'a> = BTreeMap<Vec<u8>, Option<&'a [u8]>>;

fn wanted_chunks<'a>(
    prefix: [u8; 2],
    entries: impl Iterator<Item = (&'a [u8], &'a [u8])>,
) -> Result<Changes<'a>, Error> {
    let mut changes = BTreeMap::new();
    for (name, value) in entries {
        for index in 0..value.len().div_ceil(CHUNK_BYTES).max(1) {
            let key = [&prefix[..], name, &(index as u64).to_be_bytes()].concat();
            let start = index * CHUNK_BYTES;
            let part = &value[start..value.len().min(start + CHUNK_BYTES)];
            if changes.insert(key, Some(part)).is_some() {
                return Err(Error::Corrupt);
            }
        }
    }
    Ok(changes)
}

fn reconcile(changes: &mut Changes<'_>, cursor: kv::Cursor<'_>) -> Result<(), Error> {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unselected_staged_records_survive_restart_without_replacing_the_head() {
        let directory = std::env::temp_dir().join(format!(
            "checkpoint-staging-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&directory).unwrap();
        let store = TabletStore::open(&directory).unwrap();
        let value = vec![3; 300_000];
        let old = [(b"old".as_slice(), value.as_slice())];
        store
            .stage_recovery_records(b"first", old.into_iter())
            .unwrap();

        // All chunks can be staged before the head publication fails.
        let invalid_head = vec![0; kv::MAX_VALUE_SIZE + 1];
        let new = [(b"new".as_slice(), b"next".as_slice())];
        assert!(store
            .stage_recovery_records(&invalid_head, new.into_iter())
            .is_err());
        drop(store);

        let store = TabletStore::open_existing(&directory).unwrap();
        let selected = store.recovery_records().unwrap().unwrap();
        assert_eq!(selected.head, b"first");
        assert_eq!(selected.entries.len(), 1);
        assert_eq!(selected.entries[b"old".as_slice()], value);
        let replacement = [(b"replacement".as_slice(), b"final".as_slice())];
        store
            .stage_recovery_records(b"second", replacement.into_iter())
            .unwrap();
        drop(store);

        let store = TabletStore::open_existing(&directory).unwrap();
        let selected = store.recovery_records().unwrap().unwrap();
        assert_eq!(selected.head, b"second");
        assert_eq!(selected.entries.len(), 1);
        assert_eq!(selected.entries[b"replacement".as_slice()], b"final");
        drop(store);
        std::fs::remove_dir_all(directory).unwrap();
    }
}
