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

use file_io::PositionedFile;
use std::cell::Cell;
use std::marker::PhantomData;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Default)]
struct Reads {
    blocks: u64,
    requests: u64,
    elapsed: Duration,
}

impl Reads {
    fn add(&mut self, other: Self) {
        self.blocks = self.blocks.wrapping_add(other.blocks);
        self.requests = self.requests.wrapping_add(other.requests);
        self.elapsed += other.elapsed;
    }
}

thread_local! {
    static TIMING: Cell<bool> = const { Cell::new(false) };
    static READS: Cell<Reads> = const {
        Cell::new(Reads { blocks: 0, requests: 0, elapsed: Duration::ZERO })
    };
}

pub(super) fn read_at(file: &PositionedFile, bytes: &mut [u8], offset: u64) -> file_io::Transfer {
    let start = io_timing_enabled().then(Instant::now);
    let transfer = file.read_up_to_at(bytes, offset);
    if transfer.bytes != 0 {
        let elapsed = start.map_or(Duration::ZERO, |start| start.elapsed());
        let blocks = ((offset % 8192) + transfer.bytes as u64).div_ceil(8192);
        let mut reads = READS.get();
        reads.add(Reads {
            blocks,
            requests: 1,
            elapsed,
        });
        READS.set(reads);
    }
    transfer
}

/// Cumulative 8 KiB pages accessed through synchronous block-region reads.
pub fn thread_block_reads() -> u64 {
    READS.get().blocks
}

/// One nonempty request can span multiple pages.
pub fn thread_read_requests() -> u64 {
    READS.get().requests
}

/// Elapsed time of the same reads, accumulated only while timing was enabled.
pub fn thread_block_read_time() -> Duration {
    READS.get().elapsed
}

pub fn io_timing_enabled() -> bool {
    TIMING.get()
}

struct Scope<'a> {
    previous: bool,
    worker: Option<(&'a WorkerIo, Reads)>,
    thread: PhantomData<*mut ()>,
}

impl Drop for Scope<'_> {
    fn drop(&mut self) {
        TIMING.set(self.previous);
        if let Some((io, before)) = self.worker {
            let after = READS.get();
            io.reads.lock().unwrap().add(Reads {
                blocks: after.blocks.wrapping_sub(before.blocks),
                requests: after.requests.wrapping_sub(before.requests),
                elapsed: after.elapsed - before.elapsed,
            });
        }
    }
}

/// Restore the calling thread's setting on every exit, including nested queries.
#[must_use]
pub fn track_io_timing(enabled: bool) -> impl Drop {
    Scope {
        previous: TIMING.replace(enabled),
        worker: None,
        thread: PhantomData,
    }
}

/// Borrow this from the leader across a thread scope. Merge once after all
/// workers join, so their reads never leak into concurrent leader cursor pulls.
#[must_use]
pub struct WorkerIo {
    timing: bool,
    reads: Mutex<Reads>,
    // Like a lock guard, only the creating thread may drop the collector.
    leader: PhantomData<MutexGuard<'static, ()>>,
}

impl Default for WorkerIo {
    fn default() -> Self {
        Self::new()
    }
}

impl WorkerIo {
    pub fn new() -> Self {
        Self {
            timing: io_timing_enabled(),
            reads: Mutex::default(),
            leader: PhantomData,
        }
    }

    #[must_use]
    pub fn enter(&self) -> impl Drop + '_ {
        Scope {
            previous: TIMING.replace(self.timing),
            worker: Some((self, READS.get())),
            thread: PhantomData,
        }
    }
}

impl Drop for WorkerIo {
    fn drop(&mut self) {
        let mut reads = READS.get();
        reads.add(*self.reads.get_mut().unwrap());
        READS.set(reads);
    }
}
