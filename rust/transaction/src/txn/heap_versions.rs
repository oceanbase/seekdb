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

//! Heap versions share a logical row lock. Until commit only the writer
//! sees the new locator. Move surviving key shares at publication, including
//! shares taken after UPDATE. The reader's lock undo position must not change.
use super::*;
use storage_row::RowKey;

#[derive(Default)]
pub(super) struct HeapVersions {
    // Successor -> (write sequence, first locator visible to other sessions).
    by_tablet: BTreeMap<TabletId, BTreeMap<RowKey, (u64, RowKey)>>,
}

impl Engine {
    pub fn link_heap_version(
        &self,
        tx: &Transaction,
        statement: &Statement,
        tablet: TabletId,
        old: &[u8],
        new: &[u8],
    ) -> Result<()> {
        self.reader.check_owner(&tx.owner)?;
        let _operation = self.lock_write_operation(tx, None)?;
        let state = self.reader.state.read().unwrap();
        self.validate_statement(&state, tx.id, statement)?;
        let entry = &state.transactions[&tx.id];
        let mut writer = entry.workspace().writer.lock().unwrap();
        let sequence = entry.current_sequence();
        writer.heap_versions.link(tablet, sequence, old, new);
        // These adjacent writes are one unindexed heap update.
        if let [.., retired, installed] = &mut writer.dml_stats[..] {
            if retired.tablet == tablet
                && installed.tablet == tablet
                && installed.first == sequence
                && retired.first + 1 == sequence
                && retired.counts.deleted == 1
                && installed.counts.inserted == 1
            {
                retired.counts.deleted = 0;
                installed.counts.inserted = 0;
                installed.counts.updated = 1;
            }
        }
        Ok(())
    }
}

impl TxEntry {
    pub(super) fn original_lock_key(
        &self,
        tablet: TabletId,
        key: &[u8],
        mode: RowLockMode,
    ) -> Option<RowKey> {
        if mode != RowLockMode::Update || self.current_sequence() == 0 {
            return None;
        }
        let writer = self.workspace().writer.lock().unwrap();
        let (seq, original) = writer.heap_versions.by_tablet.get(&tablet)?.get(key)?;
        (!self.is_undone(*seq)).then(|| original.clone())
    }
}

impl HeapVersions {
    fn link(&mut self, tablet: TabletId, sequence: u64, old: &[u8], new: &[u8]) {
        let versions = self.by_tablet.entry(tablet).or_default();
        let original = versions
            .get(old)
            .map_or_else(|| RowKey::from_slice(old), |(_, key)| key.clone());
        versions.insert(RowKey::from_slice(new), (sequence, original));
    }

    pub(super) fn publish(&self, writer: &TxEntry, live: &mut LiveState) {
        for (tablet, versions) in &self.by_tablet {
            let Some(locks) = live.row_locks.get_mut(tablet) else {
                continue;
            };
            let mut latest = BTreeMap::new();
            for (new, (seq, original)) in versions {
                if locks.contains_key(original.as_slice()) && !writer.is_undone(*seq) {
                    let target = latest.entry(original.as_slice()).or_insert((*seq, new));
                    if *seq > target.0 {
                        *target = (*seq, new);
                    }
                }
            }
            let mut readers = BTreeSet::new();
            for (old, (_, new)) in &latest {
                let owners = locks.remove(*old).expect("held through publication");
                readers.extend(owners.holders());
                locks.insert(Arc::from(new.as_slice()), owners);
            }
            for reader in readers {
                for (id, key) in live
                    .locks_by_transaction
                    .get_mut(&reader)
                    .into_iter()
                    .flatten()
                {
                    if id == tablet {
                        if let Some((_, new)) = latest.get(key.as_ref()) {
                            *key = Arc::from(new.as_slice());
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_shares_follow_only_the_published_version() {
        let writer = TxEntry::new(TxId(1));
        let tablet = TabletId(7);
        let mut versions = HeapVersions::default();
        versions.link(tablet, 2, b"a", b"b");
        versions.link(tablet, 4, b"b", b"c");
        versions.link(tablet, 6, b"c", b"d");
        writer.visibility.undo(4, 6);

        let mut live = LiveState::default();
        let readers = [TxId(2), TxId(3)];
        for reader in readers {
            let key: Arc<[u8]> = Arc::from(&b"a"[..]);
            live.row_locks
                .entry(tablet)
                .or_default()
                .entry(key.clone())
                .or_default()
                .acquire(reader, RowLockMode::KeyShare);
            live.locks_by_transaction
                .insert(reader, vec![(tablet, key)]);
        }
        versions.publish(&writer, &mut live);
        let locks = &live.row_locks[&tablet];
        assert_eq!(locks.len(), 1);
        let owners = &locks[&b"c"[..]];
        assert!(owners
            .conflicting_owner(TxId(4), RowLockMode::Update)
            .is_some());
        assert!(owners
            .conflicting_owner(TxId(4), RowLockMode::NoKeyUpdate)
            .is_none());
        for reader in readers {
            let held = &live.locks_by_transaction[&reader];
            assert_eq!(held.len(), 1);
            assert_eq!(&*held[0].1, b"c");
            State::unlink_row_lock(&mut live.row_locks, reader, tablet, &held[0].1);
        }
        assert!(live.row_locks.is_empty());
    }
}
