// Copyright (c) 2026 OceanBase.
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use std::{num::NonZeroUsize, ops::Bound, sync::TryLockError};

use transaction::{Reader, TabletId};

use crate::{Error, TabletStore, metadata::Key};

pub(crate) fn decode_floor(value: Option<Vec<u8>>) -> Result<u64, Error> {
    value.map_or(Ok(0), |value| {
        let bytes = value.as_slice().try_into().map_err(|_| Error::Corrupt)?;
        Ok(u64::from_be_bytes(bytes))
    })
}

impl TabletStore {
    /// Try one registered tablet per maintenance tick without waiting for its publisher.
    /// Compaction rewrites the whole tablet before selecting replacement roots.
    pub fn compact_next_tablet_history(&self, reader: &Reader) -> Result<usize, Error> {
        let Some(tablet) = self.next_history_tablet()? else {
            return Ok(0);
        };
        let _guard = match self.publisher(tablet)?.try_lock() {
            Ok(guard) => guard,
            Err(TryLockError::WouldBlock) => return Ok(0),
            Err(TryLockError::Poisoned(_)) => return Err(kv::Error::Poisoned.into()),
        };
        match self.compact_history_locked(reader, tablet) {
            // Tablet GC may have completed between root selection and locking.
            Err(Error::UnregisteredTablet(_)) => Ok(0),
            result => result,
        }
    }

    fn next_history_tablet(&self) -> Result<Option<TabletId>, Error> {
        let mut after = match self.history_next_after.try_lock() {
            Ok(guard) => guard,
            Err(TryLockError::WouldBlock) => return Ok(None),
            Err(TryLockError::Poisoned(_)) => return Err(kv::Error::Poisoned.into()),
        };
        let snapshot = self.store.snapshot()?;
        let root_range = Key::Root.range();
        let key = if let Some(last) = *after {
            let range = kv::Range { start: Bound::Excluded(Key::Root.for_tablet(last).to_vec()), ..root_range.clone() };
            snapshot.scan(range)?.next_key().transpose()?
        } else {
            None
        };
        let key = match key {
            Some(key) => Some(key),
            None => snapshot.scan(root_range)?.next_key().transpose()?,
        };
        let tablet = key.map(|key| {
            let tablet = Key::Root.tablet(&key).ok_or(Error::Corrupt)?;
            if tablet.0 == 0 { Err(Error::Corrupt) } else { Ok(tablet) }
        }).transpose()?;
        *after = tablet;
        Ok(tablet)
    }

    /// The caller has verified that the selected transaction checkpoint includes
    /// the retirement and that readable snapshots no longer need this tablet.
    /// A published empty shell keeps retries discoverable until this finishes.
    pub fn remove_retired_tablet(
        &self,
        tablet: TabletId,
        budget: NonZeroUsize,
    ) -> Result<bool, Error> {
        let _guard = self.lock_publisher(tablet)?;
        let tombstone = Key::Retired.for_tablet(tablet);
        let root_key = Key::Root.for_tablet(tablet);
        let expected = match self.tables.pin(tablet) {
            Ok(view) => view.table_references(),
            Err(Error::UnregisteredTablet(_)) => Vec::new(),
            Err(error) => return Err(error),
        };
        if !expected.is_empty() {
            self.tables.publish(tablet, &expected, &[], |write| {
                write.delete(&root_key)?;
                write.put(&tombstone, &[])
            })?;
            return Ok(false);
        }
        let mut already_removed = false;
        self.tables.update_metadata(&[tablet], |write| {
            if write.get(&tombstone)?.is_none() {
                if write.delete(&root_key)? {
                    write.put(&tombstone, &[])?;
                } else {
                    already_removed = true;
                }
            }
            Ok(())
        })?;
        if already_removed {
            return Ok(true);
        }

        let snapshot = self.store.snapshot()?;
        let range = kv::Range::prefix(&Key::MajorSum.for_tablet(tablet));
        let mut records = snapshot.scan(range)?;
        let mut keys = Vec::new();
        for _ in 0..budget.get().min(256) {
            let Some(key) = records.next_key().transpose()? else { break };
            keys.push(key);
        }
        let more = records.next_key().transpose()?.is_some();
        let mut write = self.store.begin()?;
        for key in keys {
            write.delete(&key)?;
        }
        if !more {
            for key in [Key::HistoryFloor, Key::Retired, Key::BackfillAttempt, Key::Sequence, Key::MajorBaseline] {
                write.delete(&key.for_tablet(tablet))?;
            }
        }
        write.commit()?;
        Ok(!more)
    }

    /// Rewrite one whole tablet while preserving the current snapshot anchors.
    /// Select the replacement roots and history floor atomically.
    pub fn compact_history(&self, reader: &Reader, tablet: TabletId) -> Result<usize, Error> {
        let _guard = self.lock_publisher(tablet)?;
        self.compact_history_locked(reader, tablet)
    }

    fn compact_history_locked(
        &self,
        reader: &Reader,
        tablet: TabletId,
    ) -> Result<usize, Error> {
        let physical = self.pin(tablet)?;
        if physical.coverage.is_none() {
            return Ok(0);
        }
        let floor = reader.oldest_readable_version().map_err(Error::Transaction)?
            .min(physical.published_through())
            .max(physical.history_floor);
        if floor <= physical.history_floor && physical.tables.len() < 4 {
            return Ok(0);
        }

        let tablet = physical.tablet;
        let major_baseline = physical.major_baseline()?.unwrap_or(0);
        let mut writer = self.row_writer(tablet)?;
        let mut removed = 0;
        let mut previous = None;
        let mut anchor_kept = false;
        let mut major_anchor_kept = false;
        for row in physical.versions()? {
            let row = row?;
            if previous.as_ref() != Some(&row.key) {
                anchor_kept = false;
                major_anchor_kept = false;
                previous = Some(row.key.clone());
            }
            let keep_major = !major_anchor_kept && row.version <= major_baseline;
            major_anchor_kept |= keep_major;
            if row.version <= floor {
                if anchor_kept && !keep_major {
                    removed += 1;
                    continue;
                }
                anchor_kept = true;
            }
            writer.append(&row)?;
        }
        let expected = physical.table_references();
        let replacement = writer.finish()?.map(std::sync::Arc::new).into_iter().collect::<Vec<_>>();
        self.tables.publish(tablet, &expected, &replacement, |write| {
            write.put(&Key::HistoryFloor.for_tablet(tablet), &floor.to_be_bytes())
        })?;
        Ok(removed)
    }

}
