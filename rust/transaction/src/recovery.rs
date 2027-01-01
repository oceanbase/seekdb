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

use std::{collections::BTreeMap, sync::Arc};

use wal::{BaseInfo, Next, Stream};

use crate::{
    checkpoint::RedoStart,
    log::{self, Decoded},
    txn::{Decision, Outcome, Reader, Publication},
    Checkpoint, EffectCommitError, Engine, Error, FrozenTabletRow, Result, Snapshot, StorageEffect, TabletId, TxId,
};

/// Durable effects that must be installed before replay advances.
pub struct ReplayEffectCommit {
    pub transaction: TxId,
    pub lsn: u64,
    pub version: u64,
    pub effects: Vec<StorageEffect<Vec<u8>>>,
    part: u64,
    reader: Arc<Reader>,
}

impl ReplayEffectCommit {
    /// Read earlier committed row versions during installation of this WAL record.
    pub fn stream_source_rows(
        &self, tablet: TabletId, lower: u64, through: u64,
    ) -> Result<crate::FrozenRows> {
        self.reader.stream_effect_source_rows(self.version, tablet, lower, through)
    }
}

struct PartialRedo {
    assembly: log::RedoAssembly,
    first_part: u64,
    start: RedoStart,
    bytes: Vec<u8>,
}

impl PartialRedo {
    fn append(
        partials: &mut BTreeMap<TxId, Self>, id: TxId, part: u64, start: RedoStart, chunk: log::RedoChunk<'_>,
    ) -> Result<Option<Self>> {
        let partial = match partials.entry(id) {
            std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::btree_map::Entry::Vacant(entry) => entry.insert(Self {
                assembly: log::RedoAssembly::start(chunk)?, first_part: part, start, bytes: Vec::new(),
            }),
        };
        partial.assembly.append(chunk)?;
        partial.bytes.extend_from_slice(chunk.bytes);
        Ok(if chunk.is_last() { partials.remove(&id) } else { None })
    }
}

/// Transaction recovery driven by the LS replay dispatcher. Recovery has no
/// foreground write API and does not append transaction decisions.
pub struct Recovery {
    wal: Stream,
    reader: Arc<Reader>,
    replay_error: Option<Error>,
    checkpoint_scn: u64,
    replay_from: u64,
    transaction_from: u64,
    redo_through: u64,
    first_replay_scn: Option<u64>,
    last_applied: Option<(u64, u64)>,
    awaiting_checkpoint: Option<BaseInfo>,
    awaiting_physical_coverage: bool,
    sealed_lsn: Option<u64>,
    effect_commit: Option<ReplayEffectCommit>,
    metadata: BTreeMap<TxId, Vec<crate::metadata::Install>>,
    partial_redo: BTreeMap<TxId, PartialRedo>,
}

impl Recovery {
    /// First WAL byte needed by any participant.
    pub fn required_wal_lsn(&self) -> u64 {
        self.replay_from
    }

    /// Transaction state and effects are already installed up to this boundary.
    pub fn checkpoint_lsn(&self) -> u64 {
        self.transaction_from
    }

    pub fn checkpoint_scn(&self) -> u64 {
        self.checkpoint_scn
    }

    pub fn open(wal: Stream, checkpoint: Option<&[u8]>) -> Result<Self> {
        Self::open_inner(wal, checkpoint, false)
    }

    /// Restore the publication baseline before replay marks new changes.
    pub fn open_selected(wal: Stream, selected: Option<crate::RestoredCheckpoint>) -> Result<Self> {
        let recovery = Self::open(wal, selected.as_ref().map(|s| s.image.as_slice()))?;
        if let Some(selected) = selected {
            recovery.reader.state.write().unwrap().transactions.records = selected.tracker;
        }
        Ok(recovery)
    }

    /// Open the native directory and install its source before allowing
    /// any replay or promotion, including on a newly created instance.
    pub fn open_paged(
        wal: Stream,
        directory: Option<crate::CheckpointDirectory>,
        source: crate::PageSource,
        bootstrap: TabletId,
    ) -> Result<Self> {
        let selected = directory.map(crate::CheckpointRecords::restore_directory).transpose()?;
        let recovery = Self::open_selected(wal, selected)?;
        {
            let mut state = recovery.reader.state.write().unwrap();
            state.tablets.bootstrap_tablet = Some(bootstrap);
            state.tablets.pages.attach(source, &state.transactions.records)?;
        }
        Ok(recovery)
    }

    /// The physical bootstrap can transfer the image ahead of WAL import.
    /// Reads and sealing wait for the exact WAL base and any physical coverage
    /// dependencies to be verified.
    pub fn open_for_import(wal: Stream, checkpoint: Option<&[u8]>) -> Result<Self> {
        Self::open_inner(wal, checkpoint, true)
    }

    fn open_inner(
        wal: Stream,
        checkpoint: Option<&[u8]>,
        allow_import: bool,
    ) -> Result<Self> {
        let bounds = wal.recovery_bounds().map_err(Error::Wal)?;
        if !bounds.integrity {
            return Err(Error::InvalidLog);
        }
        let mut awaiting_checkpoint = None;
        let (position, state, redo_range) = if let Some(image) = checkpoint {
            let (position, state, redo_range) = Checkpoint::decode(image)?;
            if position.curr_lsn < bounds.retained_lsn {
                return Err(Error::InvalidCheckpoint);
            }
            if position.curr_lsn > bounds.durable_end_lsn {
                if !allow_import || position.prev_scn <= bounds.durable_end_scn {
                    return Err(Error::InvalidCheckpoint);
                }
                awaiting_checkpoint = Some(position);
            } else if wal.replay_boundary(position.curr_lsn).map_err(Error::Wal)? != Some(position) {
                return Err(Error::InvalidCheckpoint);
            }
            (position, state, redo_range)
        } else if bounds.retained_lsn == 0 {
            (BaseInfo::ORIGIN, Publication::default(), None)
        } else {
            return Err(Error::InvalidLog);
        };
        let replay_from = redo_range.map_or(position.curr_lsn, |range| range.first.lsn);
        if replay_from < bounds.retained_lsn {
            return Err(Error::InvalidCheckpoint);
        }
        let first_replay_scn = if let Some(range) = redo_range {
            Some(range.first.scn)
        } else if checkpoint.is_some() {
            Some(position.prev_scn.saturating_add(1))
        } else {
            let mut cursor = wal.cursor(0, false);
            // Progress::begin_scn describes the first group's maximum SCN.
            match cursor.next(bounds.durable_end_scn).map_err(Error::Wal)? {
                Next::Entry => Some(cursor.scn()),
                Next::End => None,
                Next::BlockedByReplayablePoint => return Err(Error::InvalidLog),
            }
        };
        let awaiting_physical_coverage = !state.tablets.physical_dependencies.is_empty();
        Ok(Self {
            wal,
            reader: Reader::new(state),
            replay_error: None,
            checkpoint_scn: position.prev_scn,
            replay_from,
            transaction_from: position.curr_lsn,
            redo_through: redo_range.map_or(0, |range| range.last_scn),
            first_replay_scn,
            last_applied: None,
            awaiting_checkpoint,
            awaiting_physical_coverage,
            sealed_lsn: None,
            effect_commit: None,
            metadata: BTreeMap::new(),
            partial_redo: BTreeMap::new(),
        })
    }

    /// Tablets whose installed coverage must be validated before admitting reads or promotion.
    pub fn required_physical_tablets(&self) -> Vec<TabletId> {
        self.reader.state.read().unwrap().tablets.physical_dependencies.keys().copied().collect()
    }

    /// IDs requiring eager root validation. With a paged checkpoint these
    /// are creations from replay. Previously selected tablets validate on pin.
    pub fn live_tablets(&self) -> Vec<TabletId> {
        self.reader.state.read().unwrap().tablets.live_tablets.iter().copied().collect()
    }

    /// Rebuild the store's unmaterialized registrations from the selected
    /// topology. Paged checkpoints need not have faulted live pages in yet.
    pub fn checkpoint_tablets(&self) -> Result<Vec<TabletId>> {
        let state = self.reader.state.read().unwrap();
        let mut ids = state.tablets.live_tablets.clone();
        state.tablets.pages.collect_live(&mut ids)?;
        // An old snapshot can still read a retired tablet until collection.
        ids.extend(state.tablets.retired_tablets.keys().copied());
        Ok(ids.into_iter().collect())
    }

    pub fn requires_physical_root(&self, tablet: TabletId) -> Result<bool> {
        let state = self.reader.state.read().unwrap();
        Ok(state.tablets.required_root(tablet)?.is_some())
    }

    /// Verify coverage against the destination's durably installed tablet roots.
    /// Restore may retry with a fresh view after more physical data arrives.
    pub fn validate_physical_coverage(&mut self, installed: &[crate::TabletPublication]) -> Result<()> {
        let mut state = self.reader.state.write().unwrap();
        // Standalone imports supply the full ordered set. Native recovery
        // supplies just the installed roots that overlap the WAL suffix.
        let mut sorted;
        let installed = if installed.is_sorted_by_key(|root| root.tablet) {
            installed
        } else {
            sorted = installed.to_vec();
            sorted.sort_unstable_by_key(|root| root.tablet);
            &sorted
        };
        if installed.windows(2).any(|pair| pair[0].tablet == pair[1].tablet) {
            return Err(Error::PhysicalMergeRequired);
        }
        let mut proofs = installed.iter();
        for &required in state.tablets.physical_dependencies.values() {
            let proof = proofs.find(|root| root.tablet >= required.tablet);
            if !proof.is_some_and(|root| root.covers(required)) {
                return Err(Error::PhysicalMergeRequired);
            }
        }
        // Storage may have installed newer roots before the crash. They have
        // already been checked against this WAL by the storage owner.
        for &proof in installed {
            if proof.replay_lsn > self.replay_from && proof.from_exclusive == 0 {
                let required = state.tablets.required_root(proof.tablet)?;
                if required.is_some_and(|old| !proof.covers(old)) {
                    return Err(Error::PhysicalMergeRequired);
                }
                if required != Some(proof) {
                    self.reader.require_replay_coverage(&mut state, proof);
                }
            }
        }
        self.awaiting_physical_coverage = false;
        Ok(())
    }

    /// Enable historical reads before exposing a recovered engine. An older
    /// checkpoint without a retention floor can only certify its current view.
    pub fn enable_history_retention(&mut self) {
        let mut state = self.reader.state.write().unwrap();
        if state.snapshots.retained_history_floor.is_none() {
            state.snapshots.retained_history_floor = Some(if self.replay_from == 0 { 0 } else { state.latest_version });
        }
    }

    /// Validate both filters applied by the LS replay iterator.
    pub fn check_replay_start(&self, lsn: u64, scn: u64) -> Result<()> {
        if lsn > self.replay_from || self.first_replay_scn.is_some_and(|first| scn > first) {
            return Err(Error::ReplayIncomplete);
        }
        Ok(())
    }

    /// Apply a validated durable transaction record in WAL order.
    ///
    /// An effect commit pauses replay with `Error::EffectsPending`. The
    /// coordinator installs the effects at the recorded version and acknowledges
    /// the exact record before advancing the shared replay frontier.
    pub fn apply_record(&mut self, lsn: u64, scn: u64, payload: &[u8]) -> Result<()> {
        if self.sealed_lsn.is_some() {
            return Err(Error::ReplayIncomplete);
        }
        self.check_replay()?;
        if self.effect_commit.is_some() {
            return Err(Error::EffectsPending);
        }
        if lsn < self.replay_from {
            return Ok(());
        }
        self.verify_imported_checkpoint()?;
        let result = self.apply_record_inner(lsn, scn, payload);
        match result {
            Ok(()) => self.last_applied = Some((lsn, scn)),
            Err(Error::EffectsPending) => {}
            Err(error) => self.fail_replay(error),
        }
        result
    }

    /// Apply a record and install its physical effects before advancing replay.
    /// If installation fails, the same record can be retried.
    pub fn apply_record_with_effects<E>(
        &mut self,
        lsn: u64,
        scn: u64,
        payload: &[u8],
        install: impl FnOnce(&ReplayEffectCommit) -> std::result::Result<(), E>,
    ) -> std::result::Result<(), EffectCommitError<E>> {
        match self.apply_record(lsn, scn, payload) {
            Ok(()) => return Ok(()),
            Err(Error::EffectsPending) => {}
            Err(error) => return Err(EffectCommitError::Transaction(error)),
        }
        let pending = self
            .pending_effect_commit()
            .filter(|commit| commit.lsn == lsn && commit.version == scn)
            .ok_or(EffectCommitError::Transaction(Error::InvalidLog))?;
        install(pending).map_err(EffectCommitError::Install)?;
        self.acknowledge_effect_commit(lsn)
            .map_err(EffectCommitError::Transaction)
    }

    fn rows_pending(&self) -> bool {
        // A trailing padding record has an SCN but produces no replay callback.
        // Wait through the last required redo fragment, even on an active tx.
        self.redo_through != 0 && self.last_applied.is_none_or(|(_, scn)| scn < self.redo_through)
    }

    fn apply_record_inner(&mut self, lsn: u64, scn: u64, payload: &[u8]) -> Result<()> {
        if self
            .last_applied
            .is_some_and(|(last_lsn, last_scn)| lsn <= last_lsn || scn <= last_scn)
            || scn == 0
            || scn == u64::MAX
        {
            return Err(Error::InvalidLog);
        }
        let checkpointed = lsn < self.transaction_from;
        if !checkpointed && self.rows_pending() {
            return Err(Error::ReplayIncomplete);
        }
        let (id, part, event) = log::decode(self.wal.max_log_body_size(), payload)?;
        let mut state = self.reader.state.write().unwrap();
        let start = RedoStart { lsn, scn };
        if checkpointed {
            // Decisions, undo and effects are already in the checkpoint. A
            // collected transaction has no outstanding row images.
            let tablet = match &event {
                Decoded::Redo { tablet, .. } => *tablet,
                Decoded::RedoChunk(chunk) => chunk.tablet,
                _ => return Ok(()),
            };
            if covered(&state, tablet, start)?
                || !needs_checkpoint_rows(&state, id, tablet)?
            {
                return Ok(());
            }
        }
        if let Decoded::RedoChunk(chunk) = event {
            if id.0 > state.transactions.reserved_until {
                return Err(Error::InvalidLog);
            }
            if !checkpointed {
                let entry = state.transactions.replay_entry(id);
                if entry.outcome() != Outcome::Active || entry.part.checked_add(1) != Some(part)
                    || entry.sequence.checked_add(1) != Some(chunk.first)
                {
                    return Err(Error::InvalidLog);
                }
                if !chunk.is_last() { entry.part = part; }
            }
            if let Some(complete) = PartialRedo::append(&mut self.partial_redo, id, part, start, chunk)? {
                let redo = log::decode_joined_redo(&complete.bytes, id, complete.first_part, chunk)?;
                return replay_rows(&mut state, complete.start, scn, id, part, redo, checkpointed);
            }
            return Ok(());
        }
        if self.partial_redo.contains_key(&id) {
            if !matches!(event, Decoded::Decision(Decision::Abort)) {
                return Err(Error::InvalidLog);
            }
            self.partial_redo.remove(&id);
        }
        // The final metadata rows and their decision share an application
        // boundary. A checkpoint can cover both or neither. A physical flush
        // can cover the rows independently, so derive installs before skip.
        if !checkpointed {
            match &event {
                Decoded::Redo { tablet, rows, .. }
                    if rows.iter().any(|row| crate::metadata::reserved(*tablet, row.key())) =>
                {
                    let installs = self.metadata.entry(id).or_default();
                    for row in rows {
                        if let Some(install) = crate::metadata::decode(row)? {
                            installs.push(install);
                        }
                    }
                }
                Decoded::Decision(Decision::Abort) => { self.metadata.remove(&id); }
                Decoded::Decision(Decision::Commit) => {}
                _ if self.metadata.contains_key(&id) => return Err(Error::InvalidLog),
                _ => {}
            }
        }
        if matches!(event, Decoded::Redo { .. }) {
            return replay_rows(&mut state, start, scn, id, part, event, checkpointed);
        }
        if let (Decoded::Decision(Decision::Commit), Some(effects)) = (&event, self.metadata.remove(&id)) {
            let (last_part, outcome) = state
                .transactions
                .get(&id)
                .map_or((0, Outcome::Active), |entry| (entry.part, entry.outcome()));
            if id.0 > state.transactions.reserved_until
                || last_part.checked_add(1) != Some(part)
                || outcome != Outcome::Active
                || scn <= state.latest_version
                || effects.iter().any(|effect| {
                    matches!(effect.snapshot_retention(), Some(log::SnapshotRetention::HoldAt(_, version))
                        if version.get() < state.checkpoints.read_floor || version.get() >= scn)
                })
            {
                return Err(Error::InvalidLog);
            }
            if effects.iter().all(StorageEffect::installs_in_engine) {
                state.apply_decision(id, part, Decision::Commit, scn, &effects);
                return Ok(());
            }
            self.effect_commit = Some(ReplayEffectCommit {
                reader: Arc::clone(&self.reader),
                transaction: id,
                lsn,
                version: scn,
                effects,
                part,
            });
            Err(Error::EffectsPending)
        } else {
            apply(&mut state, scn, id, part, event)
        }
    }

    pub fn pending_effect_commit(&self) -> Option<&ReplayEffectCommit> {
        self.effect_commit.as_ref()
    }

    /// Export the source versions needed to install the pending effect on this replica.
    pub fn committed_source_rows(
        &self,
        lsn: u64,
        tablet: TabletId,
        lower_exclusive: u64,
        through: u64,
    ) -> Result<Vec<FrozenTabletRow>> {
        self.check_replay()?;
        let effect = self.effect_commit.as_ref().filter(|effect| effect.lsn == lsn)
            .ok_or(Error::InvalidHandle)?;
        self.reader.effect_source_rows(effect.version, tablet, lower_exclusive, through)
    }

    pub fn stream_effect_source_rows(
        &self, lsn: u64, tablet: TabletId, lower: u64, through: u64,
    ) -> Result<crate::FrozenRows> {
        self.check_replay()?;
        let effect = self.effect_commit.as_ref().filter(|effect| effect.lsn == lsn)
            .ok_or(Error::InvalidHandle)?;
        effect.stream_source_rows(tablet, lower, through)
    }

    pub fn effect_source_snapshot(&self, lsn: u64, version: u64) -> Result<crate::Snapshot> {
        self.check_replay()?;
        let effect = self.effect_commit.as_ref().filter(|effect| effect.lsn == lsn)
            .ok_or(Error::InvalidHandle)?;
        if version == 0 || version >= effect.version {
            return Err(Error::InvalidVersion);
        }
        self.reader.snapshot_at(version)
    }

    /// Acknowledge installation of the pending effects at their logged version.
    pub fn acknowledge_effect_commit(&mut self, lsn: u64) -> Result<()> {
        self.check_replay()?;
        let commit = self
            .effect_commit
            .as_ref()
            .filter(|commit| commit.lsn == lsn)
            .ok_or(Error::InvalidHandle)?;
        let version = commit.version;
        // Admission validated the decision before exposing any effects. No
        // subsequent record can change the transaction until acknowledgement.
        self.reader.state.write().unwrap().apply_decision(
            commit.transaction, commit.part, Decision::Commit, version, &commit.effects,
        );
        self.effect_commit = None;
        self.last_applied = Some((lsn, version));
        Ok(())
    }

    fn verify_imported_checkpoint(&mut self) -> Result<()> {
        if let Some(expected) = self.awaiting_checkpoint {
            let bounds = self.wal.recovery_bounds().map_err(Error::Wal)?;
            if !bounds.integrity {
                return Err(Error::InvalidLog);
            }
            if bounds.durable_end_lsn < expected.curr_lsn {
                return Err(Error::ReplayIncomplete);
            }
            if self.wal.replay_boundary(expected.curr_lsn) != Ok(Some(expected)) {
                self.fail_replay(Error::InvalidCheckpoint);
                return Err(Error::InvalidCheckpoint);
            }
            self.awaiting_checkpoint = None;
        }
        Ok(())
    }

    /// Admit a passive read at the completed shared replay SCN. The dispatcher
    /// must have applied every relevant record through this frontier.
    pub fn admit_read(&mut self, replayed_scn: u64) -> Result<Snapshot> {
        self.check_replay()?;
        if self.awaiting_physical_coverage {
            return Err(Error::PhysicalMergeRequired);
        }
        self.verify_imported_checkpoint()?;
        let bounds = self.wal.recovery_bounds().map_err(Error::Wal)?;
        if !bounds.integrity {
            return Err(Error::InvalidLog);
        }
        if self
            .effect_commit
            .as_ref()
            .is_some_and(|commit| replayed_scn >= commit.version)
        {
            return Err(Error::EffectsPending);
        }
        if self.rows_pending() || replayed_scn < self.checkpoint_scn || replayed_scn > bounds.durable_end_scn {
            return Err(Error::ReplayIncomplete);
        }
        self.reader.snapshot_at(replayed_scn)
    }

    fn check_replay(&self) -> Result<()> {
        self.replay_error.map_or(Ok(()), Err)
    }

    fn fail_replay(&mut self, error: Error) {
        self.replay_error = Some(error);
        self.reader.fence();
    }

    pub fn reader(&self) -> &Arc<Reader> {
        &self.reader
    }

    pub fn pending_row_outcome(&self, transaction: TxId, sequence: u64) -> Result<Outcome> {
        self.reader.pending_row_outcome(transaction, sequence)
    }

    pub fn outcome(&self, id: TxId) -> Result<Option<Outcome>> {
        self.check_replay()?;
        if self.awaiting_checkpoint.is_some() {
            return Err(Error::ReplayIncomplete);
        }
        Ok(self
            .reader
            .state
            .read()
            .unwrap()
            .transactions
            .get(&id)
            .map(|entry| entry.outcome()))
    }

    /// Record the drained LS replay frontier before opening local append.
    /// The coordinator must stop replay and import before sealing.
    pub fn seal(&mut self, replayed_through: u64) -> Result<()> {
        if self.awaiting_physical_coverage {
            return Err(Error::PhysicalMergeRequired);
        }
        if let Some(sealed) = self.sealed_lsn {
            return (sealed == replayed_through)
                .then_some(())
                .ok_or(Error::ReplayIncomplete);
        }
        self.check_replay()?;
        self.verify_imported_checkpoint()?;
        if self.effect_commit.is_some() {
            return Err(Error::EffectsPending);
        }
        let bounds = self.wal.recovery_bounds().map_err(Error::Wal)?;
        if !bounds.integrity {
            return Err(Error::InvalidLog);
        }
        if self.rows_pending() || replayed_through != bounds.durable_end_lsn
            || self.replay_from < bounds.retained_lsn
            || self
                .last_applied
                .is_some_and(|(lsn, scn)| lsn >= replayed_through || scn > bounds.durable_end_scn)
        {
            return Err(Error::ReplayIncomplete);
        }
        self.sealed_lsn = Some(replayed_through);
        Ok(())
    }

    pub fn check_promotion(&self) -> Result<()> {
        let sealed_lsn = self.sealed_lsn.ok_or(Error::ReplayIncomplete)?;
        self.wal.check_local_append_enabled().map_err(Error::Wal)?;
        let bounds = self.wal.recovery_bounds().map_err(Error::Wal)?;
        if !bounds.integrity {
            return Err(Error::InvalidLog);
        }
        if sealed_lsn < bounds.retained_lsn || sealed_lsn != bounds.durable_end_lsn {
            return Err(Error::ReplayIncomplete);
        }
        Ok(())
    }

    /// The coordinator calls this after the primary role is durable and ID
    /// services are ready, while foreground transaction admission is closed.
    pub fn promote(self) -> Result<Engine> {
        self.check_promotion()?;
        Engine::start(self.wal, self.reader)
    }
}

/// Below transaction_from the selected topology already reflects all committed
/// effects. An active writer may still publish its private root after the cut.
fn needs_checkpoint_rows(state: &Publication, id: TxId, tablet: TabletId) -> Result<bool> {
    let Some(entry) = state.transactions.get(&id) else { return Ok(false) };
    if let Some(&retired) = state.tablets.retired_tablets.get(&tablet) {
        return Ok(retired > state.checkpoints.read_floor && entry.outcome() != Outcome::Aborted);
    }
    match entry.outcome() {
        Outcome::Aborted => Ok(false),
        Outcome::Active => Ok(true),
        Outcome::Committed { .. } => Ok(!state.tablets.requires_registration(tablet)
            || state.tablets.live_tablets.contains(&tablet) || state.tablets.pages.contains_live(tablet)?),
    }
}

fn covered(state: &Publication, tablet: TabletId, start: RedoStart) -> Result<bool> {
    Ok(state.tablets.required_root(tablet)?
        .is_some_and(|root| start.lsn < root.replay_lsn && start.scn <= root.through))
}

fn replay_rows(
    state: &mut Publication, start: RedoStart, last_scn: u64, id: TxId, part: u64, event: Decoded<'_>, checkpointed: bool,
) -> Result<()> {
    let Decoded::Redo { tablet, first, rows } = event else { return Err(Error::InvalidLog) };
    if id.0 > state.transactions.reserved_until || first == 0 { return Err(Error::InvalidLog); }
    let last = first.checked_add(rows.len() as u64 - 1).ok_or(Error::InvalidLog)?;
    let skip = covered(state, tablet, start)?;
    let entry = if checkpointed {
        let entry = state.transactions.get(&id).ok_or(Error::InvalidCheckpoint)?;
        if part > entry.part || last > entry.sequence { return Err(Error::InvalidLog); }
        entry
    } else {
        let entry = state.transactions.replay_entry(id);
        if entry.outcome() != Outcome::Active || entry.part.checked_add(1) != Some(part)
            || entry.sequence.checked_add(1) != Some(first)
        {
            return Err(Error::InvalidLog);
        }
        entry.part = part;
        entry.sequence = last;
        &*entry
    };
    if skip { return Ok(()); }
    let installed = if checkpointed && entry.visibility.with_undo_ranges(|undo| !undo.is_empty()) {
        let mut count = 0;
        for (offset, row) in rows.iter().enumerate() {
            let sequence = first + offset as u64;
            if entry.visibility.rolled_back(sequence) { continue; }
            state.tablets.rows.install(tablet, sequence, std::slice::from_ref(row), &entry.visibility);
            count += 1;
        }
        count
    } else {
        state.tablets.rows.install(tablet, first, &rows, &entry.visibility);
        rows.len()
    };
    if installed != 0 {
        state.tablets.redo.record(tablet, start.lsn, start.scn, last_scn);
        entry.visibility.resident_rows.fetch_add(installed, std::sync::atomic::Ordering::Relaxed);
    }
    Ok(())
}

fn apply(state: &mut Publication, scn: u64, id: TxId, part: u64, event: Decoded<'_>) -> Result<()> {
    if matches!(event, Decoded::FreezeBoundary) {
        return Ok(());
    }
    if let Decoded::HistoryFloor(floor) = event {
        if floor == 0 || floor > scn {
            return Err(Error::InvalidLog);
        }
        state.snapshots.retained_history_floor = Some(state.snapshots.retained_history_floor.unwrap_or(0).max(floor));
        return Ok(());
    }
    if let Decoded::ReserveIds(through) = event {
        if through <= state.transactions.reserved_until {
            return Err(Error::InvalidLog);
        }
        state.transactions.reserved_until = through;
        return Ok(());
    }
    if id.0 > state.transactions.reserved_until {
        return Err(Error::InvalidLog);
    }
    let entry = state.transactions.replay_entry(id);
    if entry.part.checked_add(1) != Some(part) {
        return Err(Error::InvalidLog);
    }
    match event {
        Decoded::Undo { after, through }
            if entry.outcome() == Outcome::Active && after < through && through == entry.sequence =>
        {
            entry.undo(after, through);
        }
        Decoded::BranchUndo(ranges)
            if entry.outcome() == Outcome::Active
                && ranges.last().is_some_and(|range| range.through <= entry.sequence) =>
        {
            for range in ranges {
                entry.undo(range.after, range.through);
            }
        }
        Decoded::Decision(decision) if entry.outcome() == Outcome::Active
            && (decision != Decision::Commit || scn > state.latest_version) =>
        {
            state.apply_decision::<&[u8]>(id, part, decision, scn, &[]);
            return Ok(());
        }
        _ => return Err(Error::InvalidLog),
    }
    entry.part = part;
    Ok(())
}
