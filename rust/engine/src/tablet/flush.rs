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

//! Applied flush coordination and resident-row eviction.

use std::num::NonZeroUsize;
use std::time::{Duration, Instant};

use transaction::{Engine, TabletId};

use super::{publication::StagedFlush, Error, TabletStore};

// Bound the number of pinned views separately from newly encoded data.
// A single oversized tablet still makes progress in a publication of its own.
const MAX_FLUSH_TABLETS: usize = 64;
const MAX_FLUSH_BYTES: u64 = 4 << 20;

const EVICTION_BATCH: NonZeroUsize = NonZeroUsize::new(1024).unwrap();

pub(crate) struct FlushOutcome {
    /// The newly published SCN, or zero if this pass published nothing.
    /// The value remains available if subsequent cleanup fails.
    pub published_through: u64,
    /// The current coverage after maintenance, or the error from that pass.
    pub result: Result<u64, Error>,
}

impl TabletStore {
    /// Publish all applied changes, then reclaim resident and physical history.
    /// A nonzero minimum is the required published SCN.
    /// The deadline gates admission and resident eviction batches. A whole-tablet
    /// history rewrite may finish after the deadline. Resident eviction can resume
    /// from installed coverage after an interruption. Explicit checkpoints
    /// pass None so a large publication can finish its eviction batches.
    pub fn flush_and_reclaim(
        &self,
        engine: &Engine,
        tablet: TabletId,
        minimum: u64,
        deadline: impl Into<Option<Instant>>,
    ) -> FlushOutcome {
        self.flush_pass(engine, tablet, minimum, deadline.into(), true)
    }

    /// Seal bounded groups before encoding. Publisher latches protect root
    /// selection and installation separately, never batch encoding or I/O.
    /// The maintenance budget gates admission and each post-commit eviction
    /// separately so time spent preparing siblings cannot starve eviction.
    pub(crate) fn flush_checkpoint_tablets(
        &self,
        engine: &Engine,
        tablets: &[TabletId],
        budget: Option<Duration>,
    ) -> Result<(), Error> {
        // Publication proofs are tablet-local. Finish ready siblings before
        // retrying gaps once, without spinning on a delayed WAL application.
        let deferred = self.flush_checkpoint_pass(engine, tablets, budget)?;
        if !deferred.is_empty() && !self.flush_checkpoint_pass(engine, &deferred, budget)?.is_empty() {
            return Err(Error::CutoffPending);
        }
        Ok(())
    }

    fn flush_checkpoint_pass(
        &self,
        engine: &Engine,
        tablets: &[TabletId],
        budget: Option<Duration>,
    ) -> Result<Vec<TabletId>, Error> {
        let mut deferred = Vec::new();
        for group in tablets.chunks(MAX_FLUSH_TABLETS) {
            check_deadline(budget.map(|d| Instant::now() + d))?;
            let mut inputs = Vec::with_capacity(group.len());
            let mut roots = Vec::with_capacity(group.len());
            let mut unregistered = Vec::new();
            let frozen = {
                let _guards = self.lock_publishers(group.iter().copied())?;
                for (&id, root) in group.iter().zip(self.tables.pin_batch(group)?) {
                    let Some(root) = root else {
                        unregistered.push(id);
                        continue;
                    };
                    inputs.push((id, root.coverage.map_or(0, |r| r.through)));
                    roots.push(root);
                }
                match engine.freeze_memtables(&inputs) {
                    Ok(frozen) => frozen,
                    Err(error) if error.is_apply_pending() => {
                        deferred.extend_from_slice(group);
                        continue;
                    }
                    Err(error) => return Err(Error::transaction(error)),
                }
            };
            let mut batch = Vec::new();
            let mut bytes = 0;
            for (prior, export) in roots.into_iter().zip(frozen) {
                let tablet = prior.tablet;
                let Some(export) = export else {
                    deferred.push(tablet);
                    continue;
                };
                let deadline = budget.map(|d| Instant::now() + d);
                check_deadline(deadline)?;
                let physical = self.pin(tablet)?;
                // A merge may replace the pending delta base at the same SCN.
                if !std::sync::Arc::ptr_eq(&prior, &physical.view) {
                    deferred.push(tablet);
                    continue;
                }
                let staged = match self.stage_frozen(engine, physical, export) {
                    Ok(Some(staged)) => staged,
                    Ok(None) => {
                        self.resume_resident_eviction(engine, tablet, deadline)?;
                        continue;
                    }
                    Err(Error::StaleRoot) => {
                        deferred.push(tablet);
                        continue;
                    }
                    Err(error) => return Err(error),
                };
                let size = staged.new_bytes();
                if !batch.is_empty() && size > MAX_FLUSH_BYTES - bytes {
                    self.publish_checkpoint_batch(engine, &mut batch, budget)?;
                    bytes = 0;
                }
                bytes += size;
                batch.push(staged);
                if bytes >= MAX_FLUSH_BYTES {
                    self.publish_checkpoint_batch(engine, &mut batch, budget)?;
                    bytes = 0;
                }
            }
            if !batch.is_empty() {
                self.publish_checkpoint_batch(engine, &mut batch, budget)?;
            }
            // Private backfill writes may precede registration. A committed
            // export, however, must still obtain coverage from a real root.
            for tablet in unregistered {
                let (_, mut rows) = engine.freeze_committed_tablet(tablet, 0)
                    .map_err(Error::transaction)?.into_rows();
                if rows.next().transpose().map_err(Error::transaction)?.is_some() {
                    drop(rows);
                    self.flush_for_checkpoint(engine, tablet, budget.map(|d| Instant::now() + d)).result?;
                }
            }
        }
        Ok(deferred)
    }

    fn publish_checkpoint_batch(
        &self,
        engine: &Engine,
        batch: &mut Vec<StagedFlush>,
        budget: Option<Duration>,
    ) -> Result<(), Error> {
        let (installed, retry) = self.install_batch(batch)?;
        for receipt in installed {
            let deadline = budget.map(|d| Instant::now() + d);
            evict_until(deadline, || receipt.evict(engine, EVICTION_BATCH))?;
        }
        for tablet in retry {
            self.flush_for_checkpoint(engine, tablet, budget.map(|d| Instant::now() + d))
                .result?;
        }
        Ok(())
    }

    /// Periodic maintenance publishes the checkpoint before spending its
    /// separate history budget. Explicit requests keep synchronous cleanup.
    pub(super) fn flush_for_checkpoint(
        &self,
        engine: &Engine,
        tablet: TabletId,
        deadline: Option<Instant>,
    ) -> FlushOutcome {
        self.flush_pass(engine, tablet, 0, deadline, false)
    }

    fn flush_pass(
        &self,
        engine: &Engine,
        tablet: TabletId,
        minimum: u64,
        deadline: Option<Instant>,
        compact: bool,
    ) -> FlushOutcome {
        let mut published_through = 0;
        let result = (|| {
            check_deadline(deadline)?;
            if minimum != 0 {
                let through = self.pin(tablet)?.flushed_through();
                if through >= minimum {
                    return Ok(through);
                }
                engine
                    .seal_freeze_boundary(minimum)
                    .map_err(Error::transaction)?;
                if engine
                    .applied_wal_position(minimum)
                    .map_err(Error::transaction)?
                    .prev_scn
                    < minimum
                {
                    return Err(Error::CutoffPending);
                }
            }
            let through = match self.flush(engine, tablet)? {
                Some(installed) => {
                    published_through = installed.coverage().through;
                    evict_until(deadline, || installed.evict(engine, EVICTION_BATCH))?;
                    published_through
                }
                None => self.resume_resident_eviction(engine, tablet, deadline)?,
            };
            if compact && deadline.is_none_or(|end| Instant::now() < end) {
                self.compact_history(engine, tablet)?;
            }
            if through < minimum {
                Err(Error::CutoffPending)
            } else {
                Ok(through)
            }
        })();
        FlushOutcome {
            published_through,
            result,
        }
    }

    pub(super) fn publish_insert_backlog(
        &self, engine: &Engine, tx: &transaction::Transaction, tablet: TabletId,
    ) -> Result<(), Error> {
        // A stalled writer may own the last WAL record needed for another
        // publication. Its private tail has now been handed to the WAL.
        let mut deadline = Instant::now() + Duration::from_secs(8);
        for limit in [tx.deadline(), tx.statement_deadline()].into_iter().flatten() {
            deadline = deadline.min(limit);
        }
        self.assist_insert(engine, tx, tablet);
        while engine.resident_pressure().at_write_stop() && engine.has_frozen_backlog(tablet) {
            check_deadline(Some(deadline))?;
            match self.flush(engine, tablet) {
                Ok(Some(receipt)) => {
                    // Register the installed cut even if encoding consumed
                    // the remaining wait budget.
                    receipt.evict(engine, EVICTION_BATCH)?;
                }
                Ok(None) => {}
                Err(error) if error.is_publication_conflict() => {}
                Err(Error::Transaction(error)) if error.internal().is_some_and(|e| e.is_apply_pending()) => {}
                Err(error) => return Err(error),
            }
            self.assist_insert(engine, tx, tablet);
        }
        Ok(())
    }

    // At a generation boundary the export may still pin the previous
    // publication. Wait only between leases, bounded by the query deadline.
    pub(super) fn assist_insert(&self, engine: &Engine, tx: &transaction::Transaction, tablet: TabletId) {
        let pressure = engine.resident_pressure();
        let budget = if pressure.at_write_stop() { 250 } else { 2 };
        let mut deadline = Instant::now() + Duration::from_millis(budget);
        for limit in [tx.deadline(), tx.statement_deadline()].into_iter().flatten() {
            deadline = deadline.min(limit);
        }
        while engine.has_frozen_backlog(tablet) && Instant::now() < deadline {
            if self.resume_resident_eviction(engine, tablet, deadline).is_err()
                || !pressure.near_write_stop()
            {
                break;
            }
            // Give an in-flight export one scheduling turn between lease
            // acquisitions. Do not block on the writer's own unpublished tail.
            if !pressure.at_write_stop() {
                if engine.has_frozen_backlog(tablet) {
                    std::thread::sleep(deadline.saturating_duration_since(Instant::now()).min(Duration::from_millis(1)));
                }
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// Help with one already installed batch without opening cold metadata.
    /// The maintenance pass owns retries, including cache misses and busy roots.
    pub(crate) fn assist_resident_eviction(&self, engine: &Engine, tablet: TabletId) {
        let Ok(Some(view)) = self.tables.cached_view(tablet) else { return };
        if let Some(coverage) = view.coverage {
            let _ = engine.evict_installed_tablet_rows(coverage, EVICTION_BATCH);
        }
    }

    /// Resume resident-row eviction from the currently installed publication.
    pub(crate) fn resume_resident_eviction(
        &self,
        engine: &Engine,
        tablet: TabletId,
        deadline: impl Into<Option<Instant>>,
    ) -> Result<u64, Error> {
        let Some(coverage) = self.pin(tablet)?.coverage() else {
            return Ok(0);
        };
        evict_until(deadline.into(), || {
            engine
                .evict_installed_tablet_rows(coverage, EVICTION_BATCH)
                .map_err(Error::transaction)
        })?;
        Ok(coverage.through)
    }
}

fn check_deadline(deadline: Option<Instant>) -> Result<(), Error> {
    if deadline.is_some_and(|end| Instant::now() >= end) {
        return Err(Error::DeadlineExpired);
    }
    Ok(())
}

fn evict_until(
    deadline: Option<Instant>,
    mut evict: impl FnMut() -> Result<(usize, bool), Error>,
) -> Result<(), Error> {
    loop {
        check_deadline(deadline)?;
        if !evict()?.1 {
            return Ok(());
        }
    }
}
