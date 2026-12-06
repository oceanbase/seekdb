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

use std::io;
use std::ptr::NonNull;
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::Duration;
use storage_io::ffi::{request_schema_cache_release, EngineRuntime, ObServerSchemaUpdater};

const DEFAULT_INTERVAL: Duration = Duration::from_secs(15 * 60);

struct ReleaseQueue(NonNull<ObServerSchemaUpdater>);

// SAFETY: The updater accepts concurrent producers. The main thread joins the
// only Rust producer before stopping or destroying this queue.
unsafe impl Send for ReleaseQueue {}

impl ReleaseQueue {
    fn submit(&self) {
        // SAFETY: This producer contacts the live queue until it is joined.
        unsafe { request_schema_cache_release(self.0.as_ptr()) };
    }
}

pub(super) struct Worker {
    stop: Option<mpsc::SyncSender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl Worker {
    /// # Safety
    /// Keep the open engine live and drop this worker before stopping or
    /// closing the engine, including on startup failure.
    pub(super) unsafe fn start(engine: &EngineRuntime) -> io::Result<Self> {
        let queue = NonNull::new(engine.schema_release_queue())
            .map(ReleaseQueue)
            .ok_or_else(|| io::Error::other("schema cache release queue is unavailable"))?;
        let (stop, receiver) = mpsc::sync_channel::<()>(0);
        let thread = thread::Builder::new()
            .name("schema-release".into())
            .spawn(move || {
                while let Err(mpsc::RecvTimeoutError::Timeout) = receiver.recv_timeout(interval()) {
                    queue.submit();
                }
            })?;
        Ok(Self {
            stop: Some(stop),
            thread: Some(thread),
        })
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        drop(self.stop.take());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn interval() -> Duration {
    let micros = config::config::_schema_memory_recycle_interval();
    if micros > 0 {
        Duration::from_micros(micros as u64)
    } else {
        DEFAULT_INTERVAL
    }
}
