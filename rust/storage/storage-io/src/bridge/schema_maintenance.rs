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
    cached_schema_version, read_schema_snapshot_timestamp, read_storage_ddl_version,
    refresh_schema_cache, release_schema_cache, EngineRuntime, ObMultiVersionSchemaService,
};
use std::io;
use std::ptr::NonNull;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const STANDBY_REFRESH_INTERVAL: Duration = Duration::from_secs(1);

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
    standby: StandbyPoll,
    closed: bool,
}

#[derive(Default)]
enum StandbyPoll {
    #[default]
    Disabled,
    Scheduled(Instant),
    Running { stop: bool },
}

enum Task {
    Refresh(i64),
    Release,
    PollStandby,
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

    pub fn start_standby_refresh(&self) -> bool {
        let mut pending = self.inbox.pending.lock().unwrap();
        if pending.closed || matches!(pending.standby, StandbyPoll::Running { stop: true }) {
            return false;
        }
        if matches!(pending.standby, StandbyPoll::Disabled) {
            pending.standby = StandbyPoll::Scheduled(Instant::now() + STANDBY_REFRESH_INTERVAL);
            self.inbox.wake.notify_all();
        }
        true
    }

    pub fn stop_standby_refresh(&self) {
        let mut pending = self.inbox.pending.lock().unwrap();
        pending.stop_standby();
        self.inbox.wake.notify_all();
    }

    pub fn wait_standby_refresh(&self) {
        let pending = self.inbox.pending.lock().unwrap();
        drop(
            self.inbox
                .wake
                .wait_while(pending, |state| {
                    matches!(state.standby, StandbyPoll::Running { .. })
                })
                .unwrap(),
        );
    }
}

impl Pending {
    fn stop_standby(&mut self) {
        self.standby = match self.standby {
            StandbyPoll::Running { .. } => StandbyPoll::Running { stop: true },
            StandbyPoll::Disabled | StandbyPoll::Scheduled(_) => StandbyPoll::Disabled,
        };
    }
}

impl Inbox {
    fn next(&self, release_at: Instant) -> Option<Task> {
        let mut pending = self.pending.lock().unwrap();
        loop {
            if pending.closed {
                return None;
            }
            let now = Instant::now();
            if release_at <= now {
                return Some(Task::Release);
            }
            let mut wake_at = release_at;
            if let StandbyPoll::Scheduled(standby_at) = pending.standby {
                if standby_at <= now {
                    pending.standby = StandbyPoll::Running { stop: false };
                    return Some(Task::PollStandby);
                }
                wake_at = wake_at.min(standby_at);
            }
            if let Some(version) = pending.refresh_at_least.take() {
                return Some(Task::Refresh(version));
            }
            (pending, _) = self.wake.wait_timeout(pending, wake_at - now).unwrap();
        }
    }

    fn finish_standby_poll(&self) {
        let mut pending = self.pending.lock().unwrap();
        pending.standby = if matches!(pending.standby, StandbyPoll::Running { stop: false }) {
            StandbyPoll::Scheduled(Instant::now() + STANDBY_REFRESH_INTERVAL)
        } else {
            StandbyPoll::Disabled
        };
        self.wake.notify_all();
    }

    fn close(&self) {
        let mut pending = self.pending.lock().unwrap();
        pending.closed = true;
        pending.refresh_at_least = None;
        pending.stop_standby();
        self.wake.notify_all();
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
            let target = match task {
                Task::Refresh(target) => target,
                Task::Release => {
                    release_schema_cache(cache);
                    return;
                }
                Task::PollStandby => {
                    let mut timestamp = 0;
                    let status = read_schema_snapshot_timestamp(cache, &mut timestamp);
                    if status != 0 {
                        eprintln!("seekdb: catalog snapshot status failed with storage error {status}");
                        return;
                    }
                    let mut target = 0;
                    let status = read_storage_ddl_version(timestamp > 0, timestamp, &mut target);
                    if status != 0 {
                        eprintln!("seekdb: standby DDL version read failed with storage error {status}");
                        return;
                    }
                    target
                }
            };
            let mut cached = 0;
            if cached_schema_version(cache, &mut cached) && target > cached {
                refresh_schema_cache(cache);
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
                    let is_standby_poll = matches!(task, Task::PollStandby);
                    cache.run(task);
                    if is_release {
                        release_at = Instant::now() + release_interval();
                    } else if is_standby_poll {
                        worker_inbox.finish_standby_poll();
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
