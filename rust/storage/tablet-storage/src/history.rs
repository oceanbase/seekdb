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

use transaction::{Engine, TabletId};

use crate::{Error, TabletStore, key_version, prefix, publication::MAJOR_BASELINE_KEY};

pub(crate) fn read_floor(snapshot: &kv::Snapshot, tablet: TabletId) -> Result<u64, Error> {
    snapshot.get(&prefix(3, tablet))?.map_or(Ok(0), |value| {
        let bytes = value.as_slice().try_into().map_err(|_| Error::Corrupt)?;
        Ok(u64::from_be_bytes(bytes))
    })
}

impl TabletStore {
    /// Visit one registered tablet per maintenance tick.
    pub fn compact_next_tablet(&self, engine: &Engine, budget: NonZeroUsize) -> Result<usize, Error> {
        let Some(tablet) = self.next_history_tablet()? else {
            return Ok(0);
        };
        let _guard = match self.publisher(tablet)?.try_lock() {
            Ok(guard) => guard,
            Err(TryLockError::WouldBlock) => return Ok(0),
            Err(TryLockError::Poisoned(_)) => return Err(kv::Error::Poisoned.into()),
        };
        match self.compact_history_locked(engine, tablet, budget) {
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
        let root_range = kv::Range::prefix(&[0]);
        let key = if let Some(last) = *after {
            let range = kv::Range { start: Bound::Excluded(prefix(0, last).to_vec()), ..root_range.clone() };
            snapshot.scan(range)?.next_key().transpose()?
        } else {
            None
        };
        let key = match key {
            Some(key) => Some(key),
            None => snapshot.scan(root_range)?.next_key().transpose()?,
        };
        let tablet = key.map(|key| {
            let [0, id @ ..] = key.as_slice() else { return Err(Error::Corrupt) };
            let tablet = TabletId(u64::from_be_bytes(id.try_into().map_err(|_| Error::Corrupt)?));
            if tablet.0 == 0 { Err(Error::Corrupt) } else { Ok(tablet) }
        }).transpose()?;
        *after = tablet;
        Ok(tablet)
    }

    /// The catalog owner has durably retired this tablet after checking the
    /// selected transaction checkpoint and all readable snapshots.
    /// A published empty shell keeps retries discoverable until this finishes.
    pub fn remove_retired_tablet(
        &self,
        tablet: TabletId,
        budget: NonZeroUsize,
    ) -> Result<bool, Error> {
        let _guard = self.lock_publisher(tablet)?;
        let tombstone = prefix(5, tablet);
        let root_key = prefix(0, tablet);
        let pinned = self.tables.snapshot()?;
        let references = pinned.tables(tablet)?;
        if !references.is_empty() {
            let expected = references.iter().map(|table| table.reference()).collect::<Vec<_>>();
            self.tables.publish(tablet, &expected, &[], |write| {
                write.delete(&root_key)?;
                write.put(&tombstone, &[])
            })?;
            return Ok(false);
        }
        drop(pinned);
        let mut write = self.store.begin()?;
        if write.get(&tombstone)?.is_none() {
            if !write.delete(&root_key)? {
                return Ok(true);
            }
            write.put(&tombstone, &[])?;
        }
        write.commit()?;

        let snapshot = self.store.snapshot()?;
        let mut keys = Vec::new();
        let mut more = false;
        for kind in [1, crate::major_sum::MAJOR_SUM_KEY] {
            let mut records = snapshot.scan(kv::Range::prefix(&prefix(kind, tablet)))?;
            while keys.len() < budget.get() {
                let Some(key) = records.next_key().transpose()? else { break };
                keys.push(key);
            }
            if records.next_key().transpose()?.is_some() {
                more = true;
                break;
            }
        }
        drop(snapshot);
        if !keys.is_empty() {
            self.delete_physical_keys(&keys)?;
        }
        if !more {
            let mut write = self.store.begin()?;
            for kind in 2..=crate::sequence::SEQUENCE_KEY {
                write.delete(&prefix(kind, tablet))?;
            }
            write.delete(&prefix(MAJOR_BASELINE_KEY, tablet))?;
            write.commit()?;
        }
        Ok(!more)
    }

    /// Reclaim old versions in a bounded pass over one durable root.
    /// Keep the newest version at or below the floor for each key.
    pub fn compact_history(
        &self,
        engine: &Engine,
        tablet: TabletId,
        budget: NonZeroUsize,
    ) -> Result<usize, Error> {
        let _guard = self.lock_publisher(tablet)?;
        self.compact_history_locked(engine, tablet, budget)
    }

    fn compact_history_locked(
        &self,
        engine: &Engine,
        tablet: TabletId,
        budget: NonZeroUsize,
    ) -> Result<usize, Error> {
        let physical = self.pin(tablet)?;
        let floor = engine
            .oldest_readable_version()
            .map_err(Error::Transaction)?
            .min(physical.published_through());
        if !physical.tables.is_empty() {
            return self.compact_sstables(physical, floor);
        }
        let cursor_key = prefix(4, tablet);
        let resume = physical.snapshot.get(&cursor_key)?;
        if floor < physical.history_floor || (floor == physical.history_floor && resume.is_none()) {
            return Ok(0);
        }
        let mut range = kv::Range::prefix(&prefix(1, tablet));
        let major_baseline = physical.major_baseline()?.unwrap_or(0);
        let mut anchor_kept = false;
        let mut major_anchor_kept = false;
        let (floor, mut previous) = if let Some(cursor) = resume {
            (physical.history_floor, cursor)
        } else {
            // Publish the floor before deleting any records. The empty cursor
            // distinguishes a new pass from one that has completed.
            let mut write = self.store.begin()?;
            write.put(&prefix(3, tablet), &floor.to_be_bytes())?;
            write.put(&cursor_key, &[])?;
            write.commit()?;
            (floor, Vec::new())
        };
        if !previous.is_empty() {
            if !previous.starts_with(&prefix(1, tablet)) {
                return Err(Error::Corrupt);
            }
            let previous_version = key_version(&previous)?;
            anchor_kept = previous_version <= floor;
            major_anchor_kept = previous_version <= major_baseline;
            range.start = Bound::Excluded(previous.clone());
        }
        let mut rows = physical.snapshot.scan(range)?;
        let mut retired = Vec::new();
        for _ in 0..budget.get() {
            let Some(key) = rows.next_key().transpose()? else {
                break;
            };
            let version = key_version(&key)?;
            if previous.is_empty() || previous[..previous.len() - 8] != key[..key.len() - 8] {
                anchor_kept = false;
                major_anchor_kept = false;
            }
            let keep_major = !major_anchor_kept && version <= major_baseline;
            major_anchor_kept |= keep_major;
            if version <= floor {
                if anchor_kept && !keep_major {
                    retired.push(key.clone());
                }
                anchor_kept = true;
            }
            previous = key;
        }
        let more = rows.next_key().transpose()?.is_some();
        if !retired.is_empty() {
            self.delete_physical_keys(&retired)?;
        }
        let mut write = self.store.begin()?;
        if more {
            write.put(&cursor_key, &previous)?;
        } else {
            write.delete(&cursor_key)?;
        }
        write.commit()?;
        Ok(retired.len())
    }

    fn compact_sstables(&self, physical: crate::PhysicalTablet, floor: u64) -> Result<usize, Error> {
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
        let expected = physical.tables.iter().map(|table| table.reference()).collect::<Vec<_>>();
        let replacement = writer.finish()?.map(std::sync::Arc::new).into_iter().collect::<Vec<_>>();
        self.tables.publish(tablet, &expected, &replacement, |write| {
            write.put(&prefix(3, tablet), &floor.to_be_bytes())
        })?;
        Ok(removed)
    }

}
