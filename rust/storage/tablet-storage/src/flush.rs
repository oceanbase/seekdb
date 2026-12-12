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
use std::time::Instant;

use transaction::{Engine, TabletId};

use crate::{Error, TabletStore};

const EVICTION_BATCH: NonZeroUsize = NonZeroUsize::new(256).unwrap();

pub struct FlushOutcome {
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

    /// Periodic maintenance publishes the checkpoint before spending its
    /// separate history budget. Explicit requests keep synchronous cleanup.
    pub fn flush_for_checkpoint(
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
                let through = self.pin(tablet)?.published_through();
                if through >= minimum {
                    return Ok(through);
                }
                engine
                    .seal_freeze_boundary(minimum)
                    .map_err(Error::Transaction)?;
                if engine
                    .applied_wal_position(minimum)
                    .map_err(Error::Transaction)?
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
                self.compact_history(engine.reader(), tablet)?;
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

    /// Resume resident-row eviction from the currently installed publication.
    pub fn resume_resident_eviction(
        &self,
        engine: &Engine,
        tablet: TabletId,
        deadline: impl Into<Option<Instant>>,
    ) -> Result<u64, Error> {
        let Some(coverage) = self.pin(tablet)?.coverage() else {
            return Ok(0);
        };
        evict_until(deadline.into(), || {
            match engine.evict_installed_tablet_rows(coverage, EVICTION_BATCH) {
                // Another publisher may advance the root during reclamation.
                Err(transaction::Error::PhysicalMergeRequired) => Ok((0, false)),
                result => result.map_err(Error::Transaction),
            }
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
