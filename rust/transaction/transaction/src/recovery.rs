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
    log::{self, Decoded},
    txn::{Decision, Outcome, Reader, State},
    Checkpoint, EffectCommitError, Engine, Error, FrozenTabletRow, Result, Snapshot, StorageEffect, TabletId, TxId,
};

/// Durable effects that must be installed before replay advances.
pub struct ReplayEffectCommit {
    pub transaction: TxId,
    pub lsn: u64,
    pub version: u64,
    pub effects: Vec<StorageEffect<Vec<u8>>>,
    part: u64,
    storage_only: bool,
}

struct PartialRedo {
    assembly: log::RedoAssembly,
    first_part: u64,
    bytes: Vec<u8>,
}

/// Transaction recovery driven by the LS replay dispatcher. Recovery has no
/// foreground write API and does not append transaction decisions.
pub struct Recovery {
    wal: Stream,
    reader: Arc<Reader>,
    replay_error: Option<Error>,
    checkpoint_scn: u64,
    replay_from: u64,
    first_replay_scn: Option<u64>,
    last_applied: Option<(u64, u64)>,
    awaiting_checkpoint: Option<BaseInfo>,
    awaiting_physical_coverage: bool,
    sealed_lsn: Option<u64>,
    effect_commit: Option<ReplayEffectCommit>,
    partial_redo: BTreeMap<TxId, PartialRedo>,
}

impl Recovery {
    pub fn checkpoint_lsn(&self) -> u64 {
        self.replay_from
    }

    pub fn checkpoint_scn(&self) -> u64 {
        self.checkpoint_scn
    }

    #[cfg(feature = "cxx-bridge")]
    pub(crate) fn reader(&self) -> &Arc<Reader> {
        &self.reader
    }

    pub fn open(wal: Stream, checkpoint: Option<&[u8]>) -> Result<Self> {
        Self::open_inner(wal, checkpoint, false)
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
        let (replay_from, first_replay_scn, checkpoint_scn, state) = if let Some(image) = checkpoint {
            let (position, state) = Checkpoint::decode(image)?;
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
            (
                position.curr_lsn,
                Some(position.prev_scn.saturating_add(1)),
                position.prev_scn,
                state,
            )
        } else if bounds.retained_lsn == 0 {
            let mut cursor = wal.cursor(0, false);
            // Progress::begin_scn describes the first group's maximum SCN.
            let first_scn = match cursor.next(bounds.durable_end_scn).map_err(Error::Wal)? {
                Next::Entry => Some(cursor.scn()),
                Next::End => None,
                Next::BlockedByReplayablePoint => return Err(Error::InvalidLog),
            };
            (0, first_scn, 0, State::default())
        } else {
            return Err(Error::InvalidLog);
        };
        let awaiting_physical_coverage = !state.physical_dependencies.is_empty();
        Ok(Self {
            wal,
            reader: Reader::new(state),
            replay_error: None,
            checkpoint_scn,
            replay_from,
            first_replay_scn,
            last_applied: None,
            awaiting_checkpoint,
            awaiting_physical_coverage,
            sealed_lsn: None,
            effect_commit: None,
            partial_redo: BTreeMap::new(),
        })
    }

    /// Tablets whose installed coverage must be validated before admitting reads or promotion.
    pub fn required_physical_tablets(&self) -> Vec<TabletId> {
        self.reader.state.read().unwrap().physical_dependencies.keys().copied().collect()
    }

    /// Verify coverage against the destination's durably installed tablet roots.
    /// Restore may retry with a fresh view after more physical data arrives.
    pub fn validate_physical_coverage(&mut self, installed: &[crate::TabletPublication]) -> Result<()> {
        let state = self.reader.state.read().unwrap();
        if state.physical_dependencies.is_empty() {
            return Ok(());
        }
        let proofs: BTreeMap<_, _> = installed.iter().map(|&proof| (proof.tablet, proof)).collect();
        if proofs.len() != installed.len()
            || state.physical_dependencies.values().any(|&required| {
                !proofs.get(&required.tablet).is_some_and(|proof| proof.covers(required))
            })
        {
            return Err(Error::PhysicalMergeRequired);
        }
        self.awaiting_physical_coverage = false;
        Ok(())
    }

    /// Enable historical reads before exposing a recovered engine. An older
    /// checkpoint without a retention floor can only certify its current view.
    pub fn enable_history_retention(&mut self) {
        let mut state = self.reader.state.write().unwrap();
        if state.retained_history_floor.is_none() {
            state.retained_history_floor = Some(if self.replay_from == 0 { 0 } else { state.latest_version });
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
            let result = self.apply_storage_prefix(lsn, scn, payload);
            match result {
                Ok(()) | Err(Error::EffectsPending) => {}
                Err(error) => self.fail_replay(error),
            }
            return result;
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

    fn apply_storage_prefix(&mut self, lsn: u64, scn: u64, payload: &[u8]) -> Result<()> {
        if !log::is_effect_commit(payload) {
            return Ok(());
        }
        let (transaction, part, Decoded::CommitEffects(effects)) = log::decode(payload)? else {
            return Err(Error::InvalidLog);
        };
        let effects: Vec<_> = effects
            .into_iter()
            .filter(|effect| effect.kind.has_independent_checkpoint())
            .map(|effect| StorageEffect { kind: effect.kind, payload: effect.payload.to_vec() })
            .collect();
        if effects.is_empty() {
            return Ok(());
        }
        if scn == 0
            || scn > self.checkpoint_scn
            || self
                .last_applied
                .is_some_and(|(last_lsn, last_scn)| lsn <= last_lsn || scn <= last_scn)
        {
            return Err(Error::InvalidLog);
        }
        self.effect_commit = Some(ReplayEffectCommit {
            transaction,
            lsn,
            version: scn,
            effects,
            part,
            storage_only: true,
        });
        Err(Error::EffectsPending)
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
        let (id, part, event) = log::decode(payload)?;
        let mut state = self.reader.state.write().unwrap();
        if let Decoded::RedoChunk(chunk) = event {
            if id.0 > state.reserved_until {
                return Err(Error::InvalidLog);
            }
            let entry = state.transactions.replay_entry(id);
            if entry.outcome() != Outcome::Active || entry.part.checked_add(1) != Some(part)
                || entry.sequence.checked_add(1) != Some(chunk.first)
            {
                return Err(Error::InvalidLog);
            }
            let partial = match self.partial_redo.entry(id) {
                std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::btree_map::Entry::Vacant(entry) => entry.insert(PartialRedo {
                    assembly: log::RedoAssembly::start(chunk)?, first_part: part, bytes: Vec::new(),
                }),
            };
            partial.assembly.append(chunk)?;
            partial.bytes.extend_from_slice(chunk.bytes);
            if chunk.is_last() {
                let complete = self.partial_redo.remove(&id).unwrap();
                let redo = log::decode_joined_redo(&complete.bytes, id, complete.first_part, chunk)?;
                return apply(&mut state, scn, id, part, redo);
            }
            entry.part = part;
            return Ok(());
        }
        if self.partial_redo.contains_key(&id) {
            if !matches!(event, Decoded::Decision(Decision::Abort)) {
                return Err(Error::InvalidLog);
            }
            self.partial_redo.remove(&id);
        }
        if let Decoded::CommitEffects(effects) = event {
            let (last_part, outcome) = state
                .transactions
                .get(&id)
                .map_or((0, Outcome::Active), |entry| (entry.part, entry.outcome()));
            if id.0 > state.reserved_until
                || last_part.checked_add(1) != Some(part)
                || outcome != Outcome::Active
                || scn <= state.latest_version
            {
                return Err(Error::InvalidLog);
            }
            if effects.iter().all(StorageEffect::installs_in_engine) {
                state.apply_decision(id, part, Decision::Commit, scn, &effects);
                return Ok(());
            }
            self.effect_commit = Some(ReplayEffectCommit {
                transaction: id,
                lsn,
                version: scn,
                effects: effects
                    .into_iter()
                    .map(|effect| StorageEffect {
                        kind: effect.kind,
                        payload: effect.payload.to_vec(),
                    })
                    .collect(),
                part,
                storage_only: false,
            });
            Err(Error::EffectsPending)
        } else {
            apply(&mut state, scn, id, part, event)
        }
    }

    pub fn pending_effect_commit(&self) -> Option<&ReplayEffectCommit> {
        self.effect_commit.as_ref()
    }

    /// Return the source boundary for a pending effect. A storage-only replay
    /// already has the row coverage established by the original publication.
    pub fn effect_source_version(&self, lsn: u64) -> Result<Option<u64>> {
        self.check_replay()?;
        let commit = self.effect_commit.as_ref().filter(|commit| commit.lsn == lsn)
            .ok_or(Error::InvalidHandle)?;
        Ok((!commit.storage_only).then(|| self.reader.state.read().unwrap().latest_version))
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
    ) -> Result<crate::CommittedRows> {
        self.check_replay()?;
        let effect = self.effect_commit.as_ref().filter(|effect| effect.lsn == lsn)
            .ok_or(Error::InvalidHandle)?;
        self.reader.stream_effect_source_rows(effect.version, tablet, lower, through)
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
        if !commit.storage_only {
            // Admission validated the decision before exposing any effects. No
            // subsequent record can change the transaction until this acknowledgement.
            self.reader.state.write().unwrap().apply_decision(
                commit.transaction, commit.part, Decision::Commit, version, &commit.effects,
            );
        }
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
        if replayed_scn < self.checkpoint_scn || replayed_scn > bounds.durable_end_scn {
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
        if replayed_through != bounds.durable_end_lsn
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
        if sealed_lsn < bounds.retained_lsn || sealed_lsn > bounds.durable_end_lsn {
            return Err(Error::ReplayIncomplete);
        }
        let mut cursor = self.wal.cursor(sealed_lsn, false);
        loop {
            match cursor.next(bounds.durable_end_scn).map_err(Error::Wal)? {
                Next::Entry
                    if cursor.end_lsn() <= bounds.durable_end_lsn
                        && log::is_primary_metadata(cursor.payload()) => {}
                Next::End => return Ok(()),
                _ => return Err(Error::ReplayIncomplete),
            }
        }
    }

    /// The coordinator calls this after the primary role is durable and ID
    /// services are ready, while foreground transaction admission is closed.
    pub fn promote(self) -> Result<Engine> {
        self.check_promotion()?;
        Engine::start(self.wal, self.reader)
    }
}

fn apply(state: &mut State, scn: u64, id: TxId, part: u64, event: Decoded<'_>) -> Result<()> {
    if matches!(event, Decoded::FreezeBoundary) {
        return Ok(());
    }
    if let Decoded::HistoryFloor(floor) = event {
        if floor == 0 || floor > scn {
            return Err(Error::InvalidLog);
        }
        state.retained_history_floor = Some(state.retained_history_floor.unwrap_or(0).max(floor));
        return Ok(());
    }
    if let Decoded::ReserveIds(through) = event {
        if through <= state.reserved_until {
            return Err(Error::InvalidLog);
        }
        state.reserved_until = through;
        return Ok(());
    }
    if id.0 > state.reserved_until {
        return Err(Error::InvalidLog);
    }
    let entry = state.transactions.replay_entry(id);
    if entry.part.checked_add(1) != Some(part) {
        return Err(Error::InvalidLog);
    }
    match event {
        Decoded::Redo {
            tablet,
            first,
            rows,
        } if entry.outcome() == Outcome::Active && entry.sequence.checked_add(1) == Some(first) => {
            entry.sequence = entry
                .sequence
                .checked_add(rows.len() as u64)
                .ok_or(Error::InvalidLog)?;
            state.rows.install(tablet, id, first, &rows, &entry.visibility);
            entry.visibility.resident_rows.fetch_add(rows.len(), std::sync::atomic::Ordering::Relaxed);
        }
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
