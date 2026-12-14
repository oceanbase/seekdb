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

//! Each owner drops its maintenance handle before closing the engine.
use crate::{wake::MaintenanceControl, Error, StorageEngine};
use std::io::{self, Write};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

pub struct MaintenanceWorker {
    stop: MaintenanceControl,
    thread: Option<JoinHandle<()>>,
}

impl Drop for MaintenanceWorker {
    fn drop(&mut self) {
        self.stop.stop();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

// Returning from a failed background thread would leave the server accepting
// writes without a working checkpoint or trustworthy storage metadata.
pub(super) fn supervised(name: &str, run: impl FnOnce() -> Result<(), Error>) {
    let mut stderr = io::stderr();
    match catch_unwind(AssertUnwindSafe(run)) {
        Ok(Ok(())) => return,
        Ok(Err(error)) => {
            let _ = writeln!(stderr, "{name} failed: {error:?}");
        }
        Err(_) => {
            let _ = writeln!(stderr, "{name} panicked");
        }
    }
    std::process::abort();
}

impl StorageEngine {
    pub fn start_maintenance(
        self: &Arc<Self>,
        name: &'static str,
        settings: impl Fn() -> (Duration, usize) + Send + 'static,
    ) -> io::Result<MaintenanceWorker> {
        let (stop, receiver) = self.maintenance_channel()?;
        let engine = self.clone();
        let mut pool = crate::pool::Pool::new(engine.clone(), name, stop.signal());
        let thread = thread::Builder::new().name(name.into()).spawn(move || {
            supervised(name, || {
                let mut last_recycled = 0;
                loop {
                    let (interval, _) = settings();
                    if !receiver.wait(pool.idle_timeout(interval)) {
                        break;
                    }
                    let (interval, limit) = settings();
                    let completed = pool.collect(limit)?;
                    let floor = engine
                        .transaction_engine()
                        .snapshot(None)
                        .map_err(Error::Transaction)?
                        .version();
                    let report = engine
                        .maintenance
                        .lock()
                        .map_err(|_| io::Error::other("maintenance lock poisoned"))?
                        .dispatch(&engine, floor, interval, &mut pool, completed);
                    match report {
                        Ok(Some(report)) if report.recycled_through > last_recycled => {
                            last_recycled = report.recycled_through;
                            let _ = writeln!(
                                io::stderr(),
                                "{name} recycled WAL through {last_recycled}"
                            );
                        }
                        Ok(_) => {}
                        Err(error) if error.retry_maintenance() => continue,
                        Err(error) => return Err(error),
                    }
                }
                Ok(())
            })
        })?;
        Ok(MaintenanceWorker {
            stop,
            thread: Some(thread),
        })
    }
}
