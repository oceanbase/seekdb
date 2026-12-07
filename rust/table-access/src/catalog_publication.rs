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

use std::sync::{Condvar, Mutex};
use std::time::Duration;

const ALREADY_OPEN: i32 = -4005;
const NOT_OPEN: i32 = -4006;
const TIMEOUT: i32 = -4012;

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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Barrier;
    use std::thread;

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
}
