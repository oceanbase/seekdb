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

use id_allocator::{AllocateError, Allocator};

use crate::{checked, ffi, Error, Result};

const FLOOR: u64 = crate::catalog_bootstrap::identity::initial_database_id_floor();
const RESERVATION_SIZE: u64 = 256;
static OBJECT_IDS: Allocator = Allocator::new(FLOOR, RESERVATION_SIZE, i64::MAX as u64);

pub(crate) fn reset() {
    OBJECT_IDS.reset();
}

pub(crate) fn allocate(count: u64, deadline: i64) -> Result<u64> {
    let mut recovered = 0;
    checked(ffi::catalog_object_id_floor(&mut recovered))?;
    OBJECT_IDS
        .allocate(count, recovered, |upper| {
            checked(ffi::reserve_catalog_object_id_range(upper, deadline))
        })
        .map_err(|error| match error {
            AllocateError::InvalidCount => Error::InvalidArgument,
            AllocateError::Exhausted => Error::Engine(-4019),
            AllocateError::Reserve(error) => error,
        })
}
