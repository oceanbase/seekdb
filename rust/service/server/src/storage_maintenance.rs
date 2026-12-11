// Copyright (c) 2025 OceanBase.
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
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::thread::{self, JoinHandle};

use std::time::Duration;

use storage_engine::Error;
use crate::instance::Instance;
use variables::Key;

pub(crate) struct StorageMaintenanceWorker {
    stop: Sender<()>,
    thread: Option<JoinHandle<()>>,
}

impl StorageMaintenanceWorker {
    pub(crate) fn start(
        instance: Arc<Instance>,
        config: Arc<variables::instance::Config>,
    ) -> io::Result<Self> {
        let (stop, receiver) = mpsc::channel();
        let thread = thread::Builder::new()
            .name("storage-maintenance".to_owned())
            .spawn(move || {
                let mut last_recycled = 0;
                while receiver.recv_timeout(Duration::from_millis(
                    config
                        .snapshot()
                        .effective
                        .integer(Key::MAINTENANCE_INTERVAL_MS),
                )) == Err(RecvTimeoutError::Timeout)
                {
                    match tick(&instance) {
                        Ok(Some(report)) if report.recycled_through > last_recycled => {
                            last_recycled = report.recycled_through;
                            eprintln!("recycled WAL through {last_recycled}");
                        }
                        Ok(_) => {}
                        Err(error) => eprintln!("storage maintenance: {error:?}"),
                    }
                }
            })?;
        Ok(Self {
            stop,
            thread: Some(thread),
        })
    }
}

impl Drop for StorageMaintenanceWorker {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn tick(instance: &Instance) -> Result<Option<storage_engine::MaintenanceReport>, Error> {
    // The SQL service does not expose historical reads. Active snapshots
    // continue to pin their actual read versions in the transaction engine.
    let floor = instance
        .transaction_engine()
        .snapshot(None)
        .map_err(Error::Transaction)?
        .version();
    instance.maintain(floor)
}
