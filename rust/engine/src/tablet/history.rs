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

use std::{
    cmp::Reverse,
    collections::BTreeMap,
    num::NonZeroUsize,
    sync::{Arc, TryLockError},
};

use transaction::{DecisionBoundary, Engine, FrozenRowVersion, Outcome, TabletId};

use super::{PinnedTable, Error, TabletStore, metadata::Key, sstable_manifest::Change};

pub(crate) fn decode_floor(value: Option<Vec<u8>>) -> Result<u64, Error> {
    value.map_or(Ok(0), |value| {
        let bytes = value.as_slice().try_into().map_err(|_| Error::Corrupt)?;
        Ok(u64::from_be_bytes(bytes))
    })
}

const FAN_IN: usize = 4;
const MAX_RUNS: usize = 12;

pub(crate) struct HistoryPlan {
    view: Arc<super::TabletView>,
    inputs: std::ops::Range<usize>,
    boundary: DecisionBoundary,
}

impl HistoryPlan {
    pub fn tablet(&self) -> TabletId { self.view.tablet }

    pub fn input_bytes(&self) -> u64 {
        self.view.tables[self.inputs.clone()].iter().map(|t| t.encoded_bytes()).sum()
    }
}

// Size tiers are derived from existing references. Prefer the cheapest
// comparable adjacent runs. Bound read amplification even with skewed sizes.
fn select_inputs(view: &super::TabletView, boundary: DecisionBoundary, floor: u64, sweep: bool)
    -> Result<Option<std::ops::Range<usize>>, Error>
{
    let tables = &view.tables;
    if tables.is_empty() { return Ok(None); }
    // A cold run with a finished writer must make progress even when its
    // neighbours are too large to join it. Never pull in unrelated tables.
    let group = size_group(view, floor, sweep);
    for (index, table) in tables.iter().enumerate() {
        for id in table.pending_transactions() {
            if !matches!(table.outcome_at(id, boundary).map_err(Error::transaction)?, Outcome::Active) {
                return Ok(group.filter(|range| range.contains(&index)).or(Some(index..index + 1)));
            }
        }
    }
    // Rewriting only active histories races their next append. Let the
    // decision wake the merge, without exceeding the normal run limit.
    if !sweep && tables.len() < MAX_RUNS && tables.iter().all(|table| table.has_pending()) {
        return Ok(None);
    }
    Ok(group)
}

fn size_group(view: &super::TabletView, floor: u64, sweep: bool)
    -> Option<std::ops::Range<usize>>
{
    let tables = &view.tables;
    let n = tables.len();
    let full = Some(0..n);
    if sweep && n > 1 { return full; }
    // A released snapshot can leave most bytes in one oversized run.
    // A partial merge may already have advanced the floor past that run.
    // Keep normal tiering when a major baseline needs a second anchor.
    if (2..=MAX_RUNS).contains(&n) && view.major_baseline.is_none() {
        let history = tables.iter().map(|t| t.estimated_history_bytes(floor)).sum::<u64>();
        if history != 0 && history.saturating_mul(2) >= tables.iter().map(|t| t.encoded_bytes()).sum() {
            return full;
        }
    }
    if floor <= view.history_floor && n < FAN_IN { return None; }
    if n == 1 { return full; }
    let sizes: Vec<_> = tables.iter().map(|t| t.encoded_bytes()).collect();
    // Keep a tiny tablet in one block when possible. Splitting it would
    // strand a short tail once the partial merge advances the history floor.
    if sizes.iter().sum::<u64>() <= 64 << 10 { return full; }
    if let Some((i, _)) = sizes.windows(FAN_IN).enumerate()
        .filter(|(_, group)| n >= MAX_RUNS ||
            *group.iter().max().unwrap() <= group.iter().min().unwrap().saturating_mul(2))
        .min_by_key(|(_, group)| group.iter().sum::<u64>())
    {
        return Some(i..i + FAN_IN);
    }
    let largest = *sizes.iter().max().unwrap();
    let rest = sizes.iter().sum::<u64>() - largest;
    (largest <= 64 << 10 || largest <= rest.saturating_mul(2)).then_some(0..n)
}

// Only an append-only publication can commute with a history rewrite.
// Holding the input view pins identities, even if a root gets evicted.
fn compatible(current: &Arc<super::TabletView>, input: &Arc<super::TabletView>) -> bool {
    Arc::ptr_eq(current, input)
        || (current.coverage.zip(input.coverage).is_some_and(|(now, old)| {
                now.through > old.through && now.covers(old)
            })
            && current.major_baseline == input.major_baseline
            && current.history_floor == input.history_floor
            && current.backfill == input.backfill
            && current.tables.len() >= input.tables.len()
            && current.tables.iter().zip(&input.tables).all(|(a, b)| a.same_root(b)))
}

impl TabletStore {
    /// Poll only tablets whose physical generation can still need work.
    /// Pending transactions and old snapshots can become reclaimable without
    /// another write. Leave their candidates in rotation until publication.
    pub(crate) fn history_candidates(&self, after: Option<TabletId>, limit: usize) -> Result<Vec<TabletId>, Error> {
        Ok(self.tables.history_candidates(after, limit)?)
    }

    /// Pin the generation used to estimate work. Recheck it under the
    /// publisher latch, since a concurrent flush may change the input range.
    pub fn plan_history(&self, engine: &Engine, tablet: TabletId, sweep: bool) -> Result<Option<HistoryPlan>, Error> {
        let view = match self.tables.pin(tablet) {
            Ok(view) => view,
            Err(Error::UnregisteredTablet(_)) => return Ok(None),
            Err(error) => return Err(error),
        };
        let oldest = engine.reader().oldest_readable_version().map_err(Error::transaction)?;
        // The builder pins its source snapshot until the last run. Once
        // that version is no longer readable, an interrupted build must
        // not prevent compaction of subsequent write-only changes.
        if matches!(view.backfill, Some(super::Backfill::Pending(v)) if oldest <= v.get()) {
            return Ok(None);
        }
        let boundary = engine.decision_boundary().map_err(Error::transaction)?;
        let floor = oldest.min(view.flushed_through());
        let Some(inputs) = select_inputs(&view, boundary, floor, sweep)? else { return Ok(None) };
        Ok(Some(HistoryPlan { view, inputs, boundary }))
    }

    pub fn try_compact_history(
        &self,
        engine: &transaction::Engine,
        tablet: TabletId,
    ) -> Result<usize, Error> {
        match self.plan_history(engine, tablet, false)? {
            Some(plan) => self.execute_history(engine, plan),
            None => Ok(0),
        }
    }

    pub fn execute_history(&self, engine: &Engine, plan: HistoryPlan) -> Result<usize, Error> {
        let tablet = plan.tablet();
        let guard = match self.publisher(tablet)?.try_lock() {
            Ok(guard) => guard,
            Err(TryLockError::WouldBlock) => return Ok(0),
            Err(TryLockError::Poisoned(_)) => return Err(crate::kv::Error::Poisoned.into()),
        };
        let work = || {
            let HistoryPlan { view, inputs, boundary } = plan;
            if !compatible(&self.tables.pin(tablet)?, &view) { return Ok(0); }
            // Encoding and block I/O may take seconds. The view pins all
            // sources while unrelated publishers on this stripe make progress.
            drop(guard);
            self.rewrite_history(engine, view, boundary, None, Some(inputs))
        };
        match work() {
            // Tablet GC may have completed between root selection and locking.
            Err(Error::UnregisteredTablet(_)) => Ok(0),
            result => result,
        }
    }

    /// The caller pins checkpoint selection and excludes readers and publishers.
    /// Remove roots together, then clean up auxiliary metadata under the durable
    /// tombstones. A missing root and marker mean an earlier attempt finished.
    pub(crate) fn remove_retired_tablets(
        &self,
        ids: &[TabletId],
        budget: NonZeroUsize,
    ) -> Result<Vec<TabletId>, Error> {
        let _guards = self.lock_publishers(ids.iter().copied())?;
        let roots = self.tables.pin_batch(ids)?;
        let mut changes = Vec::new();
        let mut cleanup = Vec::new();
        for (&id, root) in ids.iter().zip(roots) {
            if let Some(old) = root {
                let had_tables = !old.tables.is_empty();
                changes.push(Change::Retire(old));
                if had_tables {
                    continue;
                }
            }
            cleanup.push(id);
        }
        if !changes.is_empty() {
            self.tables.publish_group(changes)?;
            self.retirement_epoch.fetch_add(1, std::sync::atomic::Ordering::Release);
        }

        let snapshot = self.store.snapshot()?;
        let mut remaining = budget.get();
        let mut keys = Vec::new();
        let mut finished = Vec::new();
        'tablet: for id in cleanup {
            if snapshot.get(&Key::Retired.for_tablet(id))?.is_some() {
                {
                    let range = crate::kv::Range::prefix(&Key::MajorSum.for_tablet(id));
                    let mut records = snapshot.scan_keys(range)?;
                    for _ in 0..remaining.min(256) {
                        let Some(key) = records.next().transpose()? else { break };
                        keys.push(key);
                        remaining -= 1;
                    }
                    if records.next().transpose()?.is_some() {
                        continue 'tablet;
                    }
                }
                for key in [Key::HistoryFloor, Key::Retired, Key::InitialBound, Key::MajorBaseline] {
                    keys.push(key.for_tablet(id).to_vec());
                }
            }
            finished.push(id);
        }
        if !keys.is_empty() {
            let mut write = self.store.begin()?;
            for key in keys {
                write.delete(&key)?;
            }
            write.commit()?;
        }
        Ok(finished)
    }

    /// Rewrite one whole tablet while preserving the current snapshot anchors.
    /// Select the replacement roots and history floor atomically.
    pub fn compact_history(&self, engine: &Engine, tablet: TabletId) -> Result<usize, Error> {
        let _guard = self.lock_publisher(tablet)?;
        self.rewrite_all(engine, tablet, None)
    }

    /// Materialize the baseline anchors in the same rewrite that selects the cutoff.
    pub fn install_major_baseline(&self, engine: &Engine, tablet: TabletId, version: u64) -> Result<(), Error> {
        let _guard = self.lock_publisher(tablet)?;
        self.rewrite_all(engine, tablet, Some(version)).map(|_| ())
    }

    fn rewrite_all(&self, engine: &Engine, tablet: TabletId, baseline: Option<u64>) -> Result<usize, Error> {
        let view = self.tables.pin(tablet)?;
        let boundary = engine.decision_boundary().map_err(Error::transaction)?;
        self.rewrite_history(engine, view, boundary, baseline, None)
    }

    fn rewrite_history(
        &self,
        engine: &Engine,
        physical: Arc<super::TabletView>,
        boundary: DecisionBoundary,
        baseline: Option<u64>,
        inputs: Option<std::ops::Range<usize>>,
    ) -> Result<usize, Error> {
        let installed = physical.major_baseline()?.unwrap_or(0);
        if let Some(version) = baseline {
            if version == 0 { return Err(Error::InvalidExport); }
            if installed >= version { return Ok(0); }
            if physical.flushed_through() < version { return Err(Error::CutoffPending); }
            physical.check_history(version)?;
        }
        if physical.coverage.is_none() {
            return Ok(0);
        }
        let floor = engine.reader().oldest_readable_version().map_err(Error::transaction)?
            .min(physical.flushed_through())
            .max(physical.history_floor);
        let background = inputs.is_some();
        let range = inputs.unwrap_or(0..physical.tables.len());
        let selected = physical.with_tables(physical.tables[range.clone()].to_vec());
        // Keep one decision per writer for the entire merge. An active writer
        // may commit while the new macroblocks are being built.
        let mut outcomes = BTreeMap::new();
        for table in &selected.tables {
            for id in table.pending_transactions() {
                if let std::collections::btree_map::Entry::Vacant(slot) = outcomes.entry(id) {
                    let outcome = table.outcome_at(id, boundary).map_err(Error::transaction)?;
                    slot.insert(outcome);
                }
            }
        }
        let resolved = outcomes.values().any(|&outcome| outcome != Outcome::Active);
        if baseline.is_none() && !resolved && floor <= physical.history_floor
            && selected.tables.len() < FAN_IN && (!background || selected.tables.len() < 2) {
            return Ok(0);
        }

        let tablet = physical.tablet;
        let major_baseline = baseline.unwrap_or(installed);
        // A newly resolved row may belong to a generation absent from every
        // selected SSTable. Its DDL is visible after the decision boundary.
        let layout = if selected.tables.iter().any(|table| table.layout().is_none()) {
            self.committed_layout(engine, tablet)?
        } else {
            selected.tables.iter().filter_map(|t| t.layout())
                .max_by_key(|schema| schema.generation()).cloned()
        };
        let mut writer = self.row_writer(tablet)?.with_layout(layout).map_err(Error::sstable)?;
        let mut removed = 0;
        writer.merge_ranges::<MergeError>(
            &selected.tables,
            boundary.scn(),
            |writer, lower, upper| {
                let mut previous = None;
                let mut anchor_kept = false;
                let mut major_anchor_kept = false;
                let rows = selected.disk_rows(selected.key_range(lower, upper), false);
                for entry in rows.sequenced(&outcomes) {
                    let (sequence, row) = entry.map_err(MergeError)?;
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
                    if sequence == u64::MAX {
                        writer.append(&row)?;
                    } else {
                        let version = FrozenRowVersion::Resolved { version: row.version, sequence };
                        writer.append_version(&row.key, version, &row.data)?;
                    }
                }
                Ok(())
            },
        ).map_err(|err| err.0)?;
        let mut replacement = writer.finish().map_err(Error::sstable)?.map(PinnedTable::new).into_iter().collect::<Vec<_>>();
        if outcomes.values().any(|&outcome| outcome == Outcome::Active) {
            let mut pending_writer = self.row_writer(tablet)?;
            let mut streams: Vec<_> = selected.tables.iter().filter(|table| table.has_pending()).map(|table|
                table.pending_rows().filter_map(|row| match row {
                    Ok(row) => match row.version {
                        FrozenRowVersion::Pending { transaction, sequence } if outcomes[&transaction] == Outcome::Active =>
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
                        Some(Err(_)) => return Err(Error::sstable(stream.next().unwrap().unwrap_err())),
                        _ => (),
                    }
                }
                let Some((index, _)) = first else { break };
                let (key, data) = streams[index].next().unwrap().map_err(Error::sstable)?;
                if previous.as_ref() != Some(&key) {
                    let (row_key, transaction, Reverse(sequence)) = &key;
                    pending_writer.append_version(row_key, FrozenRowVersion::Pending {
                        transaction: *transaction, sequence: *sequence,
                    }, &data).map_err(Error::sstable)?;
                    previous = Some(key);
                }
            }
            if let Some(table) = pending_writer.finish().map_err(Error::sstable)?.map(PinnedTable::new) {
                table.bind_decisions(|id,_| selected.tables.iter().find_map(|t| t.decision(id))
                    .ok_or(transaction::Error::ReplayIncomplete)).map_err(Error::transaction)?;
                replacement.push(table);
            }
        }
        // Synchronous callers already hold the latch. Splice into the current
        // root so a flush that won the race keeps its suffix and WAL coverage.
        let _guard = background.then(|| self.lock_publisher(tablet)).transpose()?;
        let current = self.tables.pin(tablet)?;
        if !compatible(&current, &physical) { return Ok(0); }
        let mut tables = current.tables.clone();
        tables.splice(range, replacement);
        let mut next = current.with_tables(tables);
        next.major_baseline = baseline.or(current.major_baseline);
        next.history_floor = floor;
        self.tables.publish(Change::Replace(current, next))?;
        tracing::debug!(
            tablet_id = tablet.0, inputs = selected.tables.len(), history_floor = floor,
            removed_versions = removed, "history merge published"
        );
        Ok(removed)
    }

}

// Range merging interleaves reads from the tablet and writes to the SSTable.
struct MergeError(Error);

impl From<storage::sstable::Error> for MergeError {
    fn from(error: storage::sstable::Error) -> Self {
        Self(Error::sstable(error))
    }
}
