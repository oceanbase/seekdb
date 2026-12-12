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

use std::{cmp::Reverse, collections::BTreeMap, num::NonZeroUsize, ops::Bound, sync::{Arc, TryLockError}};

use transaction::{FrozenRowVersion, Outcome, Reader, TabletId};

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
    pub fn compact_next_tablet_history(&self, engine: &transaction::Engine) -> Result<usize, Error> {
        let Some(tablet) = self.next_history_tablet()? else {
            return Ok(0);
        };
        let _guard = match self.publisher(tablet)?.try_lock() {
            Ok(guard) => guard,
            Err(TryLockError::WouldBlock) => return Ok(0),
            Err(TryLockError::Poisoned(_)) => return Err(storage_metadata::Error::Poisoned.into()),
        };
        let work = || {
            let physical = self.pin(tablet)?;
            for table in &physical.tables {
                let mut needs_flush = false;
                for id in table.pending_transactions() {
                    if matches!(table.transaction_outcome(id).map_err(Error::Transaction)?,
                        Outcome::Committed { version } if version > physical.published_through()) {
                        needs_flush = true;
                        break;
                    }
                }
                if needs_flush {
                    if let Some(installed) = self.flush_locked(engine, tablet)? {
                        installed.evict(engine, NonZeroUsize::new(256).unwrap())?;
                    }
                    break;
                }
            }
            self.compact_history_locked(engine.reader(), tablet, None)
        };
        match work() {
            // Tablet GC may have completed between root selection and locking.
            Err(Error::UnregisteredTablet(_)) => Ok(0),
            result => result,
        }
    }

    fn next_history_tablet(&self) -> Result<Option<TabletId>, Error> {
        let mut after = match self.history_next_after.try_lock() {
            Ok(guard) => guard,
            Err(TryLockError::WouldBlock) => return Ok(None),
            Err(TryLockError::Poisoned(_)) => return Err(storage_metadata::Error::Poisoned.into()),
        };
        let snapshot = self.store.snapshot()?;
        let root_range = Key::Root.range();
        let key = if let Some(last) = *after {
            let range = storage_metadata::Range { start: Bound::Excluded(Key::Root.for_tablet(last).to_vec()), ..root_range.clone() };
            snapshot.scan_keys(range)?.next().transpose()?
        } else {
            None
        };
        let key = match key {
            Some(key) => Some(key),
            None => snapshot.scan_keys(root_range)?.next().transpose()?,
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
        let range = storage_metadata::Range::prefix(&Key::MajorSum.for_tablet(tablet));
        let mut records = snapshot.scan_keys(range)?;
        let mut keys = Vec::new();
        for _ in 0..budget.get().min(256) {
            let Some(key) = records.next().transpose()? else { break };
            keys.push(key);
        }
        let more = records.next().transpose()?.is_some();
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
        self.compact_history_locked(reader, tablet, None)
    }

    /// Materialize the baseline anchors in the same rewrite that selects the cutoff.
    pub fn install_major_baseline(&self, reader: &Reader, tablet: TabletId, version: u64) -> Result<(), Error> {
        let _guard = self.lock_publisher(tablet)?;
        self.compact_history_locked(reader, tablet, Some(version)).map(|_| ())
    }

    fn compact_history_locked(
        &self,
        reader: &Reader,
        tablet: TabletId,
        baseline: Option<u64>,
    ) -> Result<usize, Error> {
        let physical = self.pin(tablet)?;
        let installed = physical.major_baseline()?.unwrap_or(0);
        if let Some(version) = baseline {
            if version == 0 { return Err(Error::InvalidExport); }
            if installed >= version { return Ok(0); }
            if physical.published_through() < version { return Err(Error::CutoffPending); }
            physical.check_history(version)?;
        }
        if physical.coverage.is_none() {
            return Ok(0);
        }
        let floor = reader.oldest_readable_version().map_err(Error::Transaction)?
            .min(physical.published_through())
            .max(physical.history_floor);
        // Keep one decision per writer for the entire merge. An active writer
        // may commit while the new macroblocks are being built.
        let mut outcomes = BTreeMap::new();
        for table in &physical.tables {
            for id in table.pending_transactions() {
                if let std::collections::btree_map::Entry::Vacant(slot) = outcomes.entry(id) {
                    let outcome = table.transaction_outcome(id).map_err(Error::Transaction)?;
                    slot.insert(matches!(outcome, Outcome::Active)
                        || matches!(outcome, Outcome::Committed { version } if version > physical.published_through()));
                }
            }
        }
        let resolved = outcomes.values().any(|&keep_pending| !keep_pending);
        if baseline.is_none() && !resolved && floor <= physical.history_floor && physical.tables.len() < 4 {
            return Ok(0);
        }

        let tablet = physical.tablet;
        let major_baseline = baseline.unwrap_or(installed);
        let layout = physical.tables.iter().filter_map(|t| t.layout())
            .max_by_key(|schema| schema.generation()).cloned();
        let mut writer = self.row_writer(tablet)?.with_layout(layout.clone())?;
        let mut removed = 0;
        writer.merge_ranges::<Error>(&physical.tables,physical.published_through(),|writer,lower,upper| {
            let mut previous = None;
            let mut anchor_kept = false;
            let mut major_anchor_kept = false;
            for row in physical.versions_in(lower,upper)? {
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
            Ok(())
        })?;
        let expected = physical.table_references();
        let mut replacement = writer.finish()?.map(Arc::new).into_iter().collect::<Vec<_>>();
        if outcomes.values().any(|&keep_pending| keep_pending) {
            let mut pending_writer = self.row_writer(tablet)?.with_layout(layout)?;
            let mut streams: Vec<_> = physical.tables.iter().filter(|table| table.has_pending()).map(|table|
                table.version_rows(storage_metadata::Range::all(), false).filter_map(|row| match row {
                    Ok(row) => match row.version {
                        FrozenRowVersion::Pending { transaction, sequence } if outcomes[&transaction] =>
                            Some(Ok(((row.key, transaction, Reverse(sequence)), row.data))),
                        _ => None,
                    },
                    Err(error) => Some(Err(error)),
                }).peekable()
            ).collect();
            let mut previous = None;
            loop {
                let mut first = None;
                for (index, stream) in streams.iter_mut().enumerate() {
                    match stream.peek() {
                        Some(Ok((key, _))) if first.is_none_or(|(_, other)| key < other) =>
                            first = Some((index, key)),
                        Some(Err(_)) => return Err(stream.next().unwrap().unwrap_err().into()),
                        _ => (),
                    }
                }
                let Some((index, _)) = first else { break };
                let (key, data) = streams[index].next().unwrap()?;
                if previous.as_ref() != Some(&key) {
                    let (row_key, transaction, Reverse(sequence)) = &key;
                    pending_writer.append_version(row_key, FrozenRowVersion::Pending {
                        transaction: *transaction, sequence: *sequence,
                    }, &data)?;
                    previous = Some(key);
                }
            }
            if let Some(table) = pending_writer.finish()? {
                table.bind_transactions(reader).map_err(Error::Transaction)?;
                replacement.push(Arc::new(table));
            }
        }
        self.tables.publish(tablet, &expected, &replacement, |write| {
            if let Some(version) = baseline {
                write.put(&Key::MajorBaseline.for_tablet(tablet), &version.to_be_bytes())?;
            }
            write.put(&Key::HistoryFloor.for_tablet(tablet), &floor.to_be_bytes())
        })?;
        Ok(removed)
    }

}
