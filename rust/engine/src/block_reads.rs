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

//! Merge worker block counts only after the leader has joined every worker.
use std::marker::PhantomData;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::MutexGuard;

#[must_use]
#[derive(Default)]
pub struct WorkerIo {
    blocks: AtomicU64,
    // Only the leader may update its thread-local counter on drop.
    leader: PhantomData<MutexGuard<'static, ()>>,
}

impl WorkerIo {
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn enter(&self) -> impl Drop + '_ {
        WorkerReads { blocks: &self.blocks, start: super::thread_block_reads(), thread: PhantomData }
    }
}

struct WorkerReads<'a> {
    blocks: &'a AtomicU64,
    start: u64,
    thread: PhantomData<*mut ()>,
}

impl Drop for WorkerReads<'_> {
    fn drop(&mut self) {
        let reads = super::thread_block_reads().wrapping_sub(self.start);
        self.blocks.fetch_add(reads, Ordering::Relaxed);
    }
}

impl Drop for WorkerIo {
    fn drop(&mut self) {
        storage::io::merge_worker_reads(*self.blocks.get_mut());
    }
}
