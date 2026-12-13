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

//! Runtime catalog refresh and recovery around the physical schema cache.

use crate::ffi::{CatalogIncrementalState, CatalogRefreshStorage};
use crate::{checked, Error, Result};
use std::pin::Pin;

const UNSET_VERSION: i64 = -1;
const TRY_AGAIN: Error = Error::Engine(-4023);
const TIMEOUT: Error = Error::Engine(-4012);

pub(crate) fn refresh_runtime_catalog(mut storage: Pin<&mut CatalogRefreshStorage>) -> Result<()> {
    if storage.needs_full_rebuild() {
        return checked(storage.apply_full());
    }

    let mut target = UNSET_VERSION;
    checked(storage.read_target_version(&mut target))?;
    let applied = if target > storage.refreshed_version() {
        apply_incremental(storage.as_mut())
    } else {
        Ok(())
    };
    if target == UNSET_VERSION {
        return applied;
    }

    // Publish the observed journal tail even if cache application failed.
    let published = checked(storage.publish_version(target));
    applied.and(published)
}

struct CatalogVersions {
    core: i64,
    journal: i64,
}

fn apply_incremental(mut storage: Pin<&mut CatalogRefreshStorage>) -> Result<()> {
    let started_at = storage.refresh_clock_micros();
    let mut state = CatalogIncrementalState {
        local_version: UNSET_VERSION,
        bootstrap_floor: UNSET_VERSION,
        deadline: 0,
    };
    checked(storage.begin_incremental(&mut state))?;
    let mut observed = CatalogVersions { core: 0, journal: UNSET_VERSION };
    let mut retrying = false;
    let result = loop {
        if let Err(error) = checked(storage.check_refresh_running()) {
            break Err(error);
        }
        if retrying && storage.refresh_clock_micros() >= state.deadline {
            break Err(TIMEOUT);
        }
        match apply_incremental_attempt(storage.as_mut(), &state, &mut observed) {
            Ok(()) => break Ok(()),
            Err(error) => {
                if !catalog_changed(&storage, &observed).unwrap_or(false) {
                    break Err(error);
                }
                retrying = true;
            }
        }
    };

    if result.is_ok() {
        storage.record_incremental_success(started_at);
    } else {
        let mut cached = state.local_version;
        if storage.read_cache_version(&mut cached) == 0 && cached != state.local_version {
            // Replay the same DDL window on the next refresh after a partial application.
            storage.restore_cache_version(state.local_version);
        }
    }
    result
}

fn apply_incremental_attempt(
    mut storage: Pin<&mut CatalogRefreshStorage>,
    state: &CatalogIncrementalState,
    observed: &mut CatalogVersions,
) -> Result<()> {
    let mut system = 0;
    checked(storage.read_catalog_versions(&mut observed.core, &mut system))?;
    let core_changed = observed.core > state.local_version;
    let system_changed = if system == 0 || system == UNSET_VERSION {
        true
    } else if observed.core > system {
        return Err(Error::Unexpected);
    } else {
        system > state.local_version
    };

    if core_changed {
        if observed.core <= state.bootstrap_floor {
            return Err(TRY_AGAIN);
        }
        checked(storage.as_mut().apply_core_version(observed.core))?;
    }
    checked(storage.read_target_version(&mut observed.journal))?;
    if core_changed || system_changed {
        if observed.journal < state.local_version {
            return Err(if state.local_version <= state.bootstrap_floor {
                TRY_AGAIN
            } else {
                Error::Unexpected
            });
        }
        if observed.core > observed.journal {
            return Err(Error::Unexpected);
        }
        checked(storage.as_mut().apply_system_version(observed.journal))?;
    }

    let mut current_core = UNSET_VERSION;
    checked(storage.read_core_version(&mut current_core))?;
    if current_core != observed.core {
        return Err(TRY_AGAIN);
    }
    checked(storage.apply_catalog_delta(state.local_version, observed.core.max(observed.journal)))
}

fn catalog_changed(storage: &CatalogRefreshStorage, observed: &CatalogVersions) -> Result<bool> {
    let mut journal = UNSET_VERSION;
    let mut core = UNSET_VERSION;
    checked(storage.read_target_version(&mut journal))?;
    checked(storage.read_core_version(&mut core))?;
    if core != observed.core {
        return Ok(true);
    }
    let mut changed = false;
    checked(storage.read_system_changes(observed.journal, journal, &mut changed))?;
    Ok(changed)
}
