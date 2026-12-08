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

use crate::{AllocateError, Allocator};

#[cxx::bridge(namespace = "oceanbase::id_allocator")]
mod ffi {
    unsafe extern "C++" {
        include!("rust/runtime/id-allocator/include/reservation_log.h");
        type IReservationLog;
        fn recovered_floor(self: &IReservationLog) -> u64;
        fn reserve(self: &IReservationLog, upper: u64, deadline: i64) -> i32;
    }

    extern "Rust" {
        type Allocator;
        fn new_allocator(floor: u64, reservation_size: u64, maximum: u64) -> Box<Allocator>;
        fn allocate_ids(
            self: &Allocator,
            log: &IReservationLog,
            count: u64,
            deadline: i64,
            last: &mut u64,
        ) -> i32;
    }
}

fn new_allocator(floor: u64, reservation_size: u64, maximum: u64) -> Box<Allocator> {
    Box::new(Allocator::new(floor, reservation_size, maximum))
}

impl Allocator {
    fn allocate_ids(
        &self,
        log: &ffi::IReservationLog,
        count: u64,
        deadline: i64,
        last: &mut u64,
    ) -> i32 {
        match self.allocate(count, log.recovered_floor(), |upper| {
            let code = log.reserve(upper, deadline);
            if code == 0 {
                Ok(())
            } else {
                Err(code)
            }
        }) {
            Ok(id) => {
                *last = id;
                0
            }
            Err(AllocateError::InvalidCount) => -4002,
            Err(AllocateError::Exhausted) => -4019,
            Err(AllocateError::Reserve(code)) => code,
        }
    }
}
