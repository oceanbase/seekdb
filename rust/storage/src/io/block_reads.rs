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

use std::cell::Cell;
use std::fs::File;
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

pub(super) fn read_at(file: &File, bytes: &mut [u8], offset: u64) -> file_io::Transfer {
    let start = io_timing_enabled().then(Instant::now);
    let transfer = file_io::read_up_to_at(file, bytes, offset);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timing_follows_nonempty_reads_and_restores_the_outer_setting() {
        let file = File::open(std::env::current_exe().unwrap()).unwrap();
        let before = thread_block_read_time();
        let requests = thread_read_requests();
        assert!(!io_timing_enabled());
        {
            let _timing = track_io_timing(true);
            read_at(&file, &mut [], 0).result.unwrap();
            {
                let _paused = track_io_timing(false);
                read_at(&file, &mut [0; 2], 8191).result.unwrap();
            }
            assert_eq!(thread_read_requests() - requests, 1);
            assert_eq!(thread_block_read_time(), before);
            read_at(&file, &mut [0; 8192], 0).result.unwrap();
            assert!(thread_block_read_time() > before);
        }
        assert!(!io_timing_enabled());
    }

    #[test]
    fn joined_workers_contribute_their_own_reads_once() {
        let _timing = track_io_timing(true);
        let file = File::open(std::env::current_exe().unwrap()).unwrap();
        let before = READS.get();
        let io = WorkerIo::new();
        let elapsed = std::thread::scope(|scope| {
            let read = || {
                let _worker = io.enter();
                read_at(&file, &mut [0; 2], 8191).result.unwrap();
                thread_block_read_time()
            };
            let first = scope.spawn(read);
            let second = scope.spawn(read);
            first.join().unwrap() + second.join().unwrap()
        });
        assert!(elapsed > Duration::ZERO);
        assert_eq!(thread_block_read_time(), before.elapsed);
        drop(io);
        assert_eq!(thread_block_read_time() - before.elapsed, elapsed);
        assert_eq!(thread_read_requests() - before.requests, 2);
        assert_eq!(thread_block_reads() - before.blocks, 4);
    }
}
