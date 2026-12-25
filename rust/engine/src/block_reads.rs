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

//! Per-thread read metrics for EXPLAIN. Storage owns the counters and the
//! thread-local timing state. Only their values and scoped guards cross the
//! engine boundary.

use std::time::Duration;

pub fn thread_block_reads() -> u64 {
    storage::io::thread_block_reads()
}

pub fn thread_read_requests() -> u64 {
    storage::io::thread_read_requests()
}

pub fn thread_block_read_time() -> Duration {
    storage::io::thread_block_read_time()
}

pub fn io_timing_enabled() -> bool {
    storage::io::io_timing_enabled()
}

#[must_use]
pub fn track_io_timing(enabled: bool) -> impl Drop {
    storage::io::track_io_timing(enabled)
}

/// Borrowed by workers, then dropped on the leader to merge their reads.
#[must_use]
#[derive(Default)]
pub struct WorkerIo(storage::io::WorkerIo);

impl WorkerIo {
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn enter(&self) -> impl Drop + '_ {
        self.0.enter()
    }
}
