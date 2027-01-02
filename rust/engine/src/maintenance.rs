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

use std::num::NonZeroUsize;
use std::time::{Duration, Instant};

use crate::{Error, StorageEngine, pool::{Completed, Job, Pool, FLUSH_TIMEOUT}};

pub const DEFAULT_MAINTENANCE_INTERVAL: Duration = Duration::from_secs(10);
pub(super) const RESIDENT_PRESSURE: usize = 16 << 20;
const EVICTION_TABLETS: NonZeroUsize = NonZeroUsize::new(64).unwrap();
const RETIRED_METADATA_BATCH: NonZeroUsize = NonZeroUsize::new(4096).unwrap();
const SWEEP_INTERVAL: Duration = Duration::from_secs(3600);

/// Progress through the applied WAL is local to one maintenance worker.
#[derive(Default)]
pub(super) struct Maintenance {
    observed_lsn: Option<u64>,
    flush: FlushSchedule,
    eviction: Option<std::ops::RangeInclusive<transaction::TabletId>>,
    writer_eviction: Option<std::ops::RangeInclusive<transaction::TabletId>>,
    checkpoint_pending: bool,
    pub(super) wake: Option<std::sync::mpsc::SyncSender<()>>,
    history: HistorySchedule,
    space_after: Option<transaction::TabletId>,
    retired_after: Option<(u64, transaction::TabletId)>,
}

#[derive(Default)]
struct HistorySchedule {
    after: Option<transaction::TabletId>,
    resume: Option<Instant>,
    last_sweep: Option<Instant>,
    sweep: bool,
    waiting: bool,
}

#[derive(Default)]
struct FlushSchedule {
    started: Option<(Instant, u64)>,
    retry: Option<Instant>,
    after: Option<transaction::TabletId>,
    end: Option<transaction::TabletId>,
}

#[derive(Debug)]
pub struct MaintenanceReport {
    pub recycled_through: u64,
}

impl Error {
    fn flush_pending(&self) -> bool {
        match self {
            Self::Tablet(crate::TabletError::CutoffPending | crate::TabletError::DeadlineExpired) => true,
            Self::Tablet(crate::TabletError::Transaction(error)) => {
                error.internal().is_some_and(|cause| cause.is_apply_pending())
            }
            _ => false,
        }
    }

    pub(super) fn retry_maintenance(&self) -> bool {
        match self {
            Self::Wal(crate::WalError(wal::Error::ApplyPending)) => true,
            Self::Transaction(error) => matches!(
                error.internal(),
                Some(transaction::Error::CheckpointRowsPending | transaction::Error::EffectsPending
                    | transaction::Error::Wal(wal::Error::ApplyPending))
            ),
            Self::Tablet(error) => error.is_publication_conflict() || self.flush_pending(),
            _ => false,
        }
    }
}

impl StorageEngine {
    /// Set the per-instance resident row watermark shared by writer pacing,
    /// flush wakeups and background admission. This does not cap process RSS.
    pub fn set_resident_pressure(&self, bytes: NonZeroUsize) {
        self.transaction_engine().set_resident_pressure(bytes);
    }

    // A newly admitted writer can protect history until its decision. With
    // back-to-back transactions the worker may never see the gap. Use it to
    // check one tablet under pressure, independently of the worker's sweep.
    pub(super) fn assist_before_write(&self) {
        let engine = self.transaction_engine();
        if !engine.resident_pressure().is_high() {
            return;
        }
        let Ok(mut maintenance) = self.maintenance.try_lock() else { return };
        let ids = engine.tablets_for_eviction(&mut maintenance.writer_eviction, NonZeroUsize::MIN);
        if let Some(&tablet) = ids.first() {
            self.tablets().assist_resident_eviction(engine, tablet);
        }
    }

    pub(super) fn wal_pressure_step(&self) -> u64 {
        (4 * self.stream.segment_size().physical_bytes()).min(32 << 20)
    }

    /// Advance one pass of storage maintenance under the caller's retention policy.
    pub fn maintain(&self, history_floor: u64) -> Result<Option<MaintenanceReport>, Error> {
        self.maintain_with_interval(history_floor, Duration::ZERO)
    }

    /// Pressure and continuation wakes can occur before the next timed pass.
    /// Checkpoint publication remains eligible on every wake.
    pub fn maintain_with_interval(
        &self, history_floor: u64, interval: Duration,
    ) -> Result<Option<MaintenanceReport>, Error> {
        self.maintenance
            .lock()
            .map_err(|_| std::io::Error::other("storage maintenance lock poisoned"))?
            .tick(self, history_floor, interval)
    }
}

impl Maintenance {
    fn tick(
        &mut self,
        instance: &StorageEngine,
        history_floor: u64,
        interval: Duration,
    ) -> Result<Option<MaintenanceReport>, Error> {
        self.run(instance, history_floor, interval, None)
    }

    pub(super) fn dispatch(
        &mut self, instance: &StorageEngine, history_floor: u64, interval: Duration,
        pool: &mut Pool, completed: Completed,
    ) -> Result<Option<MaintenanceReport>, Error> {
        self.checkpoint_pending |= completed.flushed;
        if completed.flushed {
            self.history.resume = None;
        }
        if completed.retry_flush {
            self.flush.retry = Some(Instant::now());
        }
        self.run(instance, history_floor, interval, Some(pool))
    }

    fn run(
        &mut self, instance: &StorageEngine, history_floor: u64, interval: Duration,
        mut pool: Option<&mut Pool>,
    ) -> Result<Option<MaintenanceReport>, Error> {
        let report = match self.maintain(instance, history_floor, interval, pool.as_deref_mut()) {
            Err(error) if error.retry_maintenance() => None,
            result => result?,
        };
        let tablets = instance.tablets();
        self.schedule_history(instance, interval, pool)?;
        tablets.maintain_space(
            &mut self.space_after, 4 << 20, 4 << 20, Instant::now() + Duration::from_millis(10),
        ).map_err(Error::Tablet)?;
        Ok(report)
    }

    fn schedule_history(
        &mut self, instance: &StorageEngine, interval: Duration, mut pool: Option<&mut Pool>,
    ) -> Result<(), Error> {
        let pass = &mut self.history;
        let pressured = instance.transaction_engine().resident_pressure().is_high();
        let slots = pool.as_ref().map_or(1, |p| p.merge_slots(pressured));
        pass.waiting = slots == 0 && pool.as_ref().is_some_and(|p| p.active_merges() == 0);
        if slots == 0 { return Ok(()); }
        let now = Instant::now();
        if pass.after.is_none() {
            if !interval.is_zero() && pass.resume.is_some_and(|at| at.elapsed() < interval) { return Ok(()); }
            pass.sweep = pass.last_sweep.get_or_insert(now).elapsed() >= SWEEP_INTERVAL;
        }
        let deadline = now + Duration::from_millis(100);
        let tablets = instance.tablets();
        let ids = tablets.history_candidates(pass.after, 65).map_err(Error::Tablet)?;
        let mut more = ids.len() > 64;
        let mut plans = Vec::new();
        // Bound pinned views per worker and amortize the cost of scheduling small merges.
        let capacity = match &pool {
            None => 64,
            Some(_) if pressured => 1,
            Some(_) => slots * 8,
        };
        for (index, tablet) in ids.into_iter().take(64).enumerate() {
            if plans.len() >= capacity || (index > 0 && Instant::now() >= deadline) {
                more = true;
                break;
            }
            if pool.as_ref().is_some_and(|p| p.merging(tablet)) {
                pass.after = Some(tablet);
                continue;
            }
            let plan = tablets.plan_history(instance.transaction_engine(), tablet, pass.sweep)
                .map_err(Error::Tablet)?;
            if let Some(plan) = plan {
                if pool.is_some() {
                    plans.push(plan);
                } else {
                    tablets.execute_history(instance.transaction_engine(), plan).map_err(Error::Tablet)?;
                }
            }
            pass.after = Some(tablet);
        }
        if let Some(pool) = pool.as_mut().filter(|_| !plans.is_empty()) {
            let count = slots.min(plans.len());
            let mut batches: Vec<Vec<_>> = (0..count).map(|_| Vec::new()).collect();
            for (i, plan) in plans.into_iter().enumerate() {
                batches[i % count].push(plan);
            }
            for batch in batches { pool.submit(Job::Merge(batch))?; }
            // Workers deliver the continuation signal on completion.
            if more { return Ok(()); }
        }
        if more {
            if let Some(wake) = &self.wake { let _ = wake.try_send(()); }
        } else {
            // End this ordered pass even if old snapshots keep entries alive.
            pass.after = None;
            pass.resume = Some(now);
            if pass.sweep { pass.last_sweep = Some(now); }
        }
        Ok(())
    }

    fn maintain(
        &mut self,
        instance: &StorageEngine,
        history_floor: u64,
        interval: Duration,
        mut pool: Option<&mut Pool>,
    ) -> Result<Option<MaintenanceReport>, Error> {
        let engine = instance.transaction_engine();
        let tablets = instance.tablets();

        let eviction = engine.tablets_for_eviction(&mut self.eviction, EVICTION_TABLETS);
        if self.eviction.is_some() {
            if let Some(wake) = &self.wake { let _ = wake.try_send(()); }
        }
        for tablet in &eviction {
            if pool.as_ref().is_some_and(|p| p.flushing(*tablet)) { continue; }
            tablets
                .resume_resident_eviction(
                    engine,
                    *tablet,
                    Instant::now() + FLUSH_TIMEOUT,
                )
                .map_err(Error::Tablet)?;
        }
        let applied = engine.applied_wal_position(0).map_err(Error::transaction)?;
        let advanced = self.observed_lsn != Some(applied.curr_lsn);
        if advanced && history_floor != 0 {
            engine.advance_history_floor(history_floor).map_err(Error::transaction)?;
        }

        // Flush and checkpoint have independent progress. A temporary flush
        // stall must not discard the opportunity to select a safe WAL base.
        self.checkpoint_pending |= match self.flush_batch(instance, interval, pool.as_deref_mut()) {
            Ok(attempted) => attempted,
            Err(error) if error.flush_pending() => {
                self.flush.started = None;
                true
            }
            Err(error) => return Err(error),
        };
        // One bounded batch per turn, even if the WAL did not advance or the
        // following checkpoint must retry. Continue only to the fixed pass end.
        if engine.reclaim_outcome_batch().map_err(Error::transaction)? {
            if let Some(wake) = &self.wake { let _ = wake.try_send(()); }
        }
        // An idle retirement pass can record all completions together. WAL
        // progress, flushes and evictions still publish between batches.
        self.checkpoint_pending |= advanced || !eviction.is_empty()
            || (self.retired_after.is_none() && engine.has_checkpoint_changes());
        let report = if self.checkpoint_pending {
            let recycled_through = instance.publish_checkpoint()?;
            self.observed_lsn = Some(applied.curr_lsn);
            self.checkpoint_pending = false;
            Some(MaintenanceReport { recycled_through })
        } else { None };
        self.reclaim_retired(instance, pool.as_deref())?;
        Ok(report)
    }

    fn flush_batch(&mut self, instance: &StorageEngine, interval: Duration, pool: Option<&mut Pool>) -> Result<bool, Error> {
        let slots = match &pool {
            None => 1,
            Some(pool) => {
                let free = pool.available();
                if free == 0 { return Ok(false); }
                // Give a pending history pass a turn even in sustained flush pressure.
                if self.history.waiting {
                    if free == 1 {
                        if let Some(wake) = &self.wake { let _ = wake.try_send(()); }
                        return Ok(false);
                    }
                    free - 1
                } else { free }
            }
        };
        let engine = instance.transaction_engine();
        let bounds = instance.stream.recovery_bounds().map_err(Error::wal)?;
        let pass = &mut self.flush;
        if let Some(retry) = pass.retry {
            if retry.elapsed() < interval.min(FLUSH_TIMEOUT) { return Ok(false); }
            pass.retry = None;
            pass.started = None;
        }
        // A pinned checkpoint can keep old WAL around across many worker
        // wakeups. Only new, unrecycled bytes should trigger another pass.
        let start = pass.started.map_or(bounds.retained_lsn, |(_, lsn)| lsn.max(bounds.retained_lsn));
        // Outstanding writeback already services the current high watermark.
        // Its completion wakes the worker to check pressure again. New WAL
        // growth, timed passes and continuations can still make progress.
        let pressured = bounds.durable_end_lsn.saturating_sub(start) >= instance.wal_pressure_step()
            || (engine.resident_pressure().is_high() && !pool.as_ref().is_some_and(|p| p.active_flushes()));
        if pass.after.is_none() && !pressured && pass.started.is_some_and(|(at, _)| at.elapsed() < interval) {
            return Ok(false);
        }
        let limit = if pressured { 256 } else { 64 };
        let (mut ids, end) = engine.flush_candidates(pass.after, pass.end, limit + 1)
            .map_err(Error::transaction)?;
        if pass.after.is_none() && !ids.is_empty() {
            pass.started = Some((Instant::now(), bounds.durable_end_lsn));
        }
        if ids.len() > limit {
            ids.truncate(limit);
            pass.after = ids.last().copied();
            pass.end = end;
            if let Some(wake) = &self.wake { let _ = wake.try_send(()); }
        } else {
            pass.after = None;
            pass.end = None;
        }
        if let Some(pool) = pool {
            ids.retain(|id| !pool.flushing(*id));
            if !ids.is_empty() {
                for chunk in ids.chunks(ids.len().div_ceil(slots)) {
                    pool.submit(Job::Flush(chunk.into()))?;
                }
            }
            // Only a completed publication can contribute to a checkpoint.
            return Ok(false);
        }
        if ids.is_empty() { return Ok(false); }
        Job::Flush(ids.into()).run(instance)?;
        Ok(true)
    }

    pub(super) fn reclaim_retired(&mut self, instance: &StorageEngine, pool: Option<&Pool>) -> Result<(), Error> {
        const BATCH: usize = 64;
        let engine = instance.transaction_engine();
        let mut candidates = engine.retirement_batch(self.retired_after, BATCH + 1)
            .map_err(Error::transaction)?;
        let more = candidates.len() > BATCH;
        candidates.truncate(BATCH);
        self.retired_after = if more { candidates.last().copied() } else { None };
        candidates.retain(|&(_, id)| !pool.is_some_and(|p| p.flushing(id) || p.merging(id)));
        let worked = !candidates.is_empty() && instance.checkpoint.reclaim_retired(
            engine, instance.tablets(), &candidates, RETIRED_METADATA_BATCH,
        )?;
        if more || worked {
            if let Some(wake) = &self.wake { let _ = wake.try_send(()); }
        }
        Ok(())
    }
}

pub(super) fn flush_applied_tablets(
    instance: &StorageEngine,
    per_tablet_budget: Option<Duration>,
) -> Result<(), Error> {
    let engine = instance.transaction_engine();
    let candidates = engine.tablets_for_publication().map_err(Error::transaction)?;
    instance
        .tablets()
        .flush_checkpoint_tablets(engine, &candidates, per_tablet_budget)
        .map_err(Error::Tablet)
}
