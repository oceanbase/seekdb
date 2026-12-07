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

use std::collections::BTreeMap;
use std::sync::Mutex;

const PENDING: i64 = 0;
static PINS: Mutex<BTreeMap<i64, usize>> = Mutex::new(BTreeMap::new());

// Register before obtaining a physical snapshot so a GC sample taken during
// acquisition conservatively retains all versions.
pub(crate) struct SnapshotPin(i64);

pub(crate) fn reserve_storage_snapshot() -> Box<SnapshotPin> {
    *PINS.lock().unwrap().entry(PENDING).or_default() += 1;
    Box::new(SnapshotPin(PENDING))
}

impl SnapshotPin {
    pub(crate) fn set_snapshot(&mut self, scn: i64) {
        assert!(self.0 == PENDING && scn > PENDING && scn != i64::MAX);
        let mut pins = PINS.lock().unwrap();
        *pins.entry(scn).or_default() += 1;
        remove(&mut pins, PENDING);
        self.0 = scn;
    }
}

impl Drop for SnapshotPin {
    fn drop(&mut self) {
        remove(&mut PINS.lock().unwrap(), self.0);
    }
}

fn remove(pins: &mut BTreeMap<i64, usize>, scn: i64) {
    let count = pins.get_mut(&scn).expect("snapshot pin was registered");
    *count -= 1;
    if *count == 0 {
        pins.remove(&scn);
    }
}

pub(crate) fn minimum_storage_snapshot() -> i64 {
    PINS.lock()
        .unwrap()
        .first_key_value()
        .map_or(i64::MAX, |(&scn, _)| scn)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pending_reader_and_duplicate_pins_hold_the_gc_floor() {
        let mut first = reserve_storage_snapshot();
        let mut second = reserve_storage_snapshot();
        let mut third = reserve_storage_snapshot();
        first.set_snapshot(11);
        second.set_snapshot(11);
        assert_eq!(minimum_storage_snapshot(), PENDING);
        third.set_snapshot(12);
        drop(first);
        assert_eq!(minimum_storage_snapshot(), 11);
        drop(second);
        assert_eq!(minimum_storage_snapshot(), 12);
        drop(third);
        assert_eq!(minimum_storage_snapshot(), i64::MAX);
    }
}
