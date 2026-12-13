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

use crate::catalog::timestamp_micros;
use crate::ffi::StreamReadinessSnapshot;
use crate::Error;
use std::sync::{Condvar, Mutex};
use std::time::Duration;

const ALREADY_OPEN: i32 = -4005;
const NOT_OPEN: i32 = -4006;
const TIMEOUT: i32 = -4012;
pub(crate) const FORMAL_SCHEMA_STEP: i64 = 8;

/// Allocates formal catalog revisions for a single engine. A published or
/// locally reserved revision remains a lower bound when the clock moves back.
pub(crate) struct CatalogRevisionClock {
    reserved: Mutex<i64>,
}

impl CatalogRevisionClock {
    pub(crate) fn new(initial: i64) -> Self {
        Self { reserved: Mutex::new(initial) }
    }

    pub(crate) fn latest(&self) -> i64 {
        *self.reserved.lock().unwrap()
    }

    pub(crate) fn allocate(&self, refreshed: i64, published: i64, output: &mut i64) -> i32 {
        match timestamp_micros().and_then(|now| self.reserve_at(refreshed, published, now)) {
            Ok(version) => {
                *output = version;
                0
            }
            Err(error) => error.code(),
        }
    }

    fn reserve_at(&self, refreshed: i64, published: i64, now: i64) -> crate::Result<i64> {
        let mut reserved = self.reserved.lock().unwrap();
        let lower_bound = refreshed.max(published).max(*reserved);
        let version = lower_bound.checked_add(FORMAL_SCHEMA_STEP).ok_or(Error::Unexpected)?.max(now);
        *reserved = version - version.rem_euclid(FORMAL_SCHEMA_STEP);
        Ok(*reserved)
    }
}

/// Tracks one engine's catalog publication and shutdown notifications.
#[derive(Default)]
pub(crate) struct PublicationEpoch {
    epoch: Mutex<Option<i64>>,
    changed: Condvar,
}

impl PublicationEpoch {
    pub(crate) fn open(&self) -> i32 {
        let mut epoch = self.epoch.lock().unwrap();
        if epoch.is_some() {
            return ALREADY_OPEN;
        }
        *epoch = Some(0);
        0
    }

    pub(crate) fn close(&self) {
        let mut epoch = self.epoch.lock().unwrap();
        if epoch.take().is_some() {
            self.changed.notify_all();
        }
    }

    pub(crate) fn is_open(&self) -> bool {
        self.epoch.lock().unwrap().is_some()
    }

    pub(crate) fn current(&self) -> i64 {
        self.epoch.lock().unwrap().unwrap_or(0)
    }

    pub(crate) fn advance(&self) {
        if let Some(epoch) = self.epoch.lock().unwrap().as_mut() {
            *epoch = epoch.wrapping_add(1);
            self.changed.notify_all();
        }
    }

    pub(crate) fn wait_after(&self, observed: &mut i64, timeout_ms: u64) -> i32 {
        let epoch = self.epoch.lock().unwrap();
        let seen = *observed;
        let unchanged = |epoch: &mut Option<i64>| *epoch == Some(seen);
        let (epoch, timed_out) = if timeout_ms == 0 {
            (self.changed.wait_while(epoch, unchanged).unwrap(), false)
        } else {
            let (epoch, outcome) = self
                .changed
                .wait_timeout_while(epoch, Duration::from_millis(timeout_ms), unchanged)
                .unwrap();
            (epoch, outcome.timed_out())
        };
        let Some(current) = *epoch else {
            return NOT_OPEN;
        };
        *observed = current;
        if timed_out { TIMEOUT } else { 0 }
    }
}

/// Tracks the catalog version the change stream can expose to its consumers.
#[derive(Default)]
pub(crate) struct StreamReadiness {
    state: Mutex<Option<StreamReadinessSnapshot>>,
    changed: Condvar,
}

impl StreamReadiness {
    pub(crate) fn open(&self) -> i32 {
        let mut state = self.state.lock().unwrap();
        if state.is_some() {
            return ALREADY_OPEN;
        }
        *state = Some(StreamReadinessSnapshot::default());
        0
    }

    pub(crate) fn close(&self) {
        let mut state = self.state.lock().unwrap();
        *state = None;
        self.changed.notify_all();
    }

    pub(crate) fn snapshot(&self, output: &mut StreamReadinessSnapshot) -> i32 {
        let Some(state) = *self.state.lock().unwrap() else {
            return NOT_OPEN;
        };
        *output = state;
        0
    }

    pub(crate) fn publish_ready(&self, version: i64, has_async: bool, advance_drained: bool) {
        if let Some(state) = self.state.lock().unwrap().as_mut() {
            state.ready_version = version;
            state.has_async = has_async;
            state.error = 0;
            if advance_drained {
                state.drained_version = state.drained_version.max(version);
            }
            self.changed.notify_all();
        }
    }

    pub(crate) fn publish_error(&self, error: i32) {
        if let Some(state) = self.state.lock().unwrap().as_mut() {
            state.error = error;
            self.changed.notify_all();
        }
    }

    pub(crate) fn reset(&self) {
        if let Some(state) = self.state.lock().unwrap().as_mut() {
            *state = StreamReadinessSnapshot::default();
            self.changed.notify_all();
        }
    }

    pub(crate) fn wake(&self) {
        let _state = self.state.lock().unwrap();
        self.changed.notify_all();
    }

    pub(crate) fn wait_once(
        &self,
        version: i64,
        deadline_us: i64,
        output: &mut StreamReadinessSnapshot,
        ready: &mut bool,
    ) -> i32 {
        let state = self.state.lock().unwrap();
        let Some(current) = *state else {
            return NOT_OPEN;
        };
        *output = current;
        *ready = current.ready_version == version && current.error == 0;
        if !*ready && current.error == 0 {
            let now = match timestamp_micros() {
                Ok(now) => now,
                Err(error) => return error.code(),
            };
            let wait_us = deadline_us.saturating_sub(now).min(100_000);
            if wait_us > 0 {
                // The caller revalidates the runtime catalog version after any wakeup.
                drop(self.changed.wait_timeout(state, Duration::from_micros(wait_us as u64)).unwrap());
            }
        }
        current.error
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Barrier;
    use std::thread;

    #[test]
    fn allocator_orders_clock_refresh_and_concurrent_reservations() {
        let clock = CatalogRevisionClock::new(-1);
        assert_eq!(clock.latest(), -1);
        assert_eq!(clock.reserve_at(0, 0, 107), Ok(104));
        assert_eq!(clock.reserve_at(0, 0, 1), Ok(112));
        assert_eq!(clock.reserve_at(151, 160, 2), Ok(168));
        assert_eq!(clock.reserve_at(175, 160, 2), Ok(176));
        assert_eq!(clock.reserve_at(i64::MAX, 0, 1), Err(Error::Unexpected));
        assert_eq!(clock.latest(), 176);
        thread::scope(|scope| {
            let first = scope.spawn(|| clock.reserve_at(0, 0, 3).unwrap());
            let second = scope.spawn(|| clock.reserve_at(0, 0, 3).unwrap());
            let mut versions = [first.join().unwrap(), second.join().unwrap()];
            versions.sort_unstable();
            assert_eq!(versions, [184, 192]);
        });
    }

    #[test]
    fn a_publication_can_precede_or_wake_the_waiter() {
        let signal = PublicationEpoch::default();
        assert_eq!(signal.open(), 0);
        let mut seen = signal.current();
        signal.advance();
        assert_eq!(signal.wait_after(&mut seen, 20), 0);
        assert_eq!(seen, 1);

        let ready = Barrier::new(2);
        thread::scope(|scope| {
            let waiter = scope.spawn(|| {
                ready.wait();
                assert_eq!(signal.wait_after(&mut seen, 1_000), 0);
            });
            ready.wait();
            signal.advance();
            waiter.join().unwrap();
        });
        assert_eq!(seen, 2);
    }

    #[test]
    fn reopening_starts_a_new_epoch_and_an_unchanged_epoch_times_out() {
        let signal = PublicationEpoch::default();
        let mut seen = 0;
        assert_eq!(signal.wait_after(&mut seen, 1), NOT_OPEN);
        assert_eq!(signal.open(), 0);
        assert_eq!(signal.open(), ALREADY_OPEN);
        assert_eq!(signal.wait_after(&mut seen, 1), TIMEOUT);
        assert_eq!(seen, 0);
        signal.advance();
        assert_eq!(signal.current(), 1);
        signal.close();
        assert!(!signal.is_open());
        assert_eq!(signal.open(), 0);
        assert_eq!(signal.current(), 0);
    }

    #[test]
    fn ready_proof_preserves_drained_history_across_errors_and_active_versions() {
        let readiness = StreamReadiness::default();
        let mut state = StreamReadinessSnapshot::default();
        assert_eq!(readiness.snapshot(&mut state), NOT_OPEN);
        assert_eq!(readiness.open(), 0);
        assert_eq!(readiness.open(), ALREADY_OPEN);
        readiness.publish_ready(40, false, true);
        readiness.publish_ready(32, false, true);
        readiness.publish_ready(48, true, false);
        readiness.publish_error(-5627);
        let mut ready = false;
        assert_eq!(readiness.wait_once(48, 0, &mut state, &mut ready), -5627);
        assert!(!ready);
        assert_eq!((state.ready_version, state.drained_version, state.has_async), (48, 40, true));
        readiness.publish_ready(48, true, false);
        assert_eq!(readiness.wait_once(48, 0, &mut state, &mut ready), 0);
        assert!(ready);
        readiness.reset();
        assert_eq!(readiness.snapshot(&mut state), 0);
        assert_eq!((state.ready_version, state.drained_version), (0, 0));
        readiness.close();
        assert_eq!(readiness.snapshot(&mut state), NOT_OPEN);
    }
}
