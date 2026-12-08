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

use std::sync::Mutex;

#[derive(Debug, Eq, PartialEq)]
pub enum AllocateError<E> {
    InvalidCount,
    Exhausted,
    Reserve(E),
}

struct State {
    issued: u64,
    reserved: u64,
}

/// Issues IDs from a monotonically increasing range. The reservation callback
/// must confirm durability before returning success.
pub struct Allocator {
    initial_floor: u64,
    reservation_size: u64,
    maximum: u64,
    state: Mutex<State>,
}

impl Allocator {
    pub const fn new(floor: u64, reservation_size: u64, maximum: u64) -> Self {
        assert!(floor <= maximum && reservation_size > 0);
        Self {
            initial_floor: floor,
            reservation_size,
            maximum,
            state: Mutex::new(State {
                issued: floor,
                reserved: floor,
            }),
        }
    }

    pub fn allocate<E>(
        &self,
        count: u64,
        recovered_through: u64,
        reserve_through: impl FnOnce(u64) -> Result<(), E>,
    ) -> Result<u64, AllocateError<E>> {
        if count == 0 {
            return Err(AllocateError::InvalidCount);
        }
        let mut state = self.state.lock().unwrap();
        state.issued = state.issued.max(recovered_through);
        state.reserved = state.reserved.max(recovered_through);
        let last = state
            .issued
            .checked_add(count)
            .filter(|last| *last <= self.maximum)
            .ok_or(AllocateError::Exhausted)?;
        if last > state.reserved {
            let reserved = state
                .reserved
                .saturating_add(self.reservation_size)
                .min(self.maximum)
                .max(last);
            reserve_through(reserved).map_err(AllocateError::Reserve)?;
            state.reserved = reserved;
        }
        state.issued = last;
        Ok(last)
    }

    /// Reset the cursor when replacing the engine instance.
    pub fn reset(&self) {
        *self.state.lock().unwrap() = State {
            issued: self.initial_floor,
            reserved: self.initial_floor,
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovered_reservations_skip_unused_ids() {
        let allocator = Allocator::new(100, 10, 1_000);
        assert_eq!(
            allocator.allocate(1, 0, |upper| {
                assert_eq!(upper, 110);
                Ok::<_, ()>(())
            }),
            Ok(101)
        );
        assert_eq!(
            allocator.allocate(2, 0, |_| -> Result<(), ()> {
                panic!("range already reserved")
            }),
            Ok(103)
        );
        let recovered = Allocator::new(100, 10, 1_000);
        assert_eq!(
            recovered.allocate(1, 110, |upper| {
                assert_eq!(upper, 120);
                Ok::<_, ()>(())
            }),
            Ok(111)
        );
    }

    #[test]
    fn a_failed_reservation_cannot_issue_ids() {
        let allocator = Allocator::new(100, 10, 109);
        assert_eq!(
            allocator.allocate(1, 0, |_| Err(7)),
            Err(AllocateError::Reserve(7))
        );
        assert_eq!(
            allocator.allocate(9, 0, |upper| {
                assert_eq!(upper, 109);
                Ok::<_, ()>(())
            }),
            Ok(109)
        );
        assert_eq!(
            allocator.allocate(1, 0, |_| -> Result<(), ()> { panic!("ID limit reached") }),
            Err(AllocateError::Exhausted)
        );
    }
}
