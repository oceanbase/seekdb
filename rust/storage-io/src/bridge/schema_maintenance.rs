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

use super::ffi::{
    cached_schema_version, refresh_schema_cache, release_schema_cache, EngineRuntime,
    ObMultiVersionSchemaService,
};
use std::io;
use std::ptr::NonNull;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

#[derive(Clone, Default)]
pub struct SchemaRefreshRequests {
    inbox: Arc<Inbox>,
}

#[derive(Default)]
struct Inbox {
    pending: Mutex<Pending>,
    wake: Condvar,
}

#[derive(Default)]
struct Pending {
    refresh_at_least: Option<i64>,
    closed: bool,
}

enum Task {
    Refresh(i64),
    Release,
}

impl SchemaRefreshRequests {
    pub fn clone_handle(&self) -> Box<Self> {
        Box::new(self.clone())
    }

    pub fn request_refresh(&self, version: i64) -> bool {
        let mut pending = self.inbox.pending.lock().unwrap();
        if pending.closed {
            return false;
        }
        if pending.refresh_at_least.is_none_or(|queued| queued < version) {
            pending.refresh_at_least = Some(version);
            self.inbox.wake.notify_one();
        }
        true
    }
}

impl Inbox {
    fn next(&self, release_at: Instant) -> Option<Task> {
        let mut pending = self.pending.lock().unwrap();
        loop {
            if pending.closed {
                return None;
            }
            let remaining = release_at.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Some(Task::Release);
            }
            if let Some(version) = pending.refresh_at_least.take() {
                return Some(Task::Refresh(version));
            }
            (pending, _) = self.wake.wait_timeout(pending, remaining).unwrap();
        }
    }

    fn close(&self) {
        let mut pending = self.pending.lock().unwrap();
        pending.closed = true;
        pending.refresh_at_least = None;
        self.wake.notify_one();
    }
}

struct SchemaCache(NonNull<ObMultiVersionSchemaService>);

// SAFETY: The cache supports concurrent storage callers. The Rust main thread
// keeps the open engine alive until the maintenance thread has joined.
unsafe impl Send for SchemaCache {}

impl SchemaCache {
    fn run(&self, task: Task) {
        let cache = self.0.as_ptr();
        // SAFETY: Only the maintenance thread contacts this live engine cache
        // through this handle, and the worker is joined before engine shutdown.
        unsafe {
            match task {
                Task::Refresh(target) => {
                    let mut cached = 0;
                    if cached_schema_version(cache, &mut cached) && target > cached {
                        refresh_schema_cache(cache);
                    }
                }
                Task::Release => release_schema_cache(cache),
            }
        }
    }
}

pub struct SchemaMaintenanceWorker {
    inbox: Arc<Inbox>,
    thread: Option<JoinHandle<()>>,
}

impl SchemaMaintenanceWorker {
    /// # Safety
    /// Drop this worker before stopping or closing the open engine, including
    /// on startup failure. The inbox is unique to this engine startup.
    pub unsafe fn start(
        engine: &EngineRuntime,
        requests: &SchemaRefreshRequests,
        release_interval: fn() -> Duration,
    ) -> io::Result<Self> {
        let cache = NonNull::new(engine.schema_maintenance_cache())
            .map(SchemaCache)
            .ok_or_else(|| io::Error::other("physical schema cache is unavailable"))?;
        let inbox = requests.inbox.clone();
        let worker_inbox = inbox.clone();
        let thread = thread::Builder::new()
            .name("schema-maint".into())
            .spawn(move || {
                let mut release_at = Instant::now() + release_interval();
                while let Some(task) = worker_inbox.next(release_at) {
                    let is_release = matches!(task, Task::Release);
                    cache.run(task);
                    if is_release {
                        release_at = Instant::now() + release_interval();
                    }
                }
            })?;
        Ok(Self {
            inbox,
            thread: Some(thread),
        })
    }
}

impl Drop for SchemaMaintenanceWorker {
    fn drop(&mut self) {
        self.inbox.close();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
