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

//! The private instance uses the shared tablet lifecycle with file metadata.

use crate::{Error, Result, DATASET};
use file_io::{DirectoryDurability, DirectorySyncSummary};
use std::{
    ops::Deref,
    panic::{catch_unwind, AssertUnwindSafe},
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, RecvTimeoutError, Sender},
        Arc,
    },
    thread::{self, JoinHandle},
    time::Duration,
};
use storage_engine::{SegmentSize, StorageDirectory, StorageEngine, StorageOptions};

pub(super) struct Runtime {
    core: Arc<Core>,
    stop: Sender<()>,
    worker: Option<JoinHandle<()>>,
}

pub(super) struct Core {
    instance: StorageEngine,
    fenced: AtomicBool,
}

impl Deref for Runtime {
    type Target = Core;
    fn deref(&self) -> &Core {
        &self.core
    }
}

impl Deref for Core {
    type Target = StorageEngine;
    fn deref(&self) -> &StorageEngine {
        &self.instance
    }
}

impl Runtime {
    pub(super) fn open(
        directory: &Path,
        create: bool,
        durability: DirectoryDurability,
        summary: &mut DirectorySyncSummary,
    ) -> Result<Arc<Self>> {
        let options = StorageOptions {
            wal_segment_size: SegmentSize::Small,
            table_layout: tablet_storage::TableLayout::compact(),
            directory_durability: durability,
        };
        let directory = StorageDirectory::open(directory, create)?;
        let metadata = storage_metadata::Store::open_with_durability(
            &directory.metadata_path(), directory.can_create_metadata(), durability, summary,
        ).map_err(storage_engine::Error::from)?;
        let instance = StorageEngine::open_directory(directory, options, metadata, summary)?;
        let core = Arc::new(Core {
            instance,
            fenced: AtomicBool::new(false),
        });
        let (stop, receiver) = mpsc::channel();
        let work = Arc::clone(&core);
        let worker = thread::Builder::new()
            .name("kv-maintenance".into())
            .spawn(move || {
                while receiver.recv_timeout(Duration::from_secs(10))
                    == Err(RecvTimeoutError::Timeout)
                {
                    match catch_unwind(AssertUnwindSafe(|| work.maintain_once())) {
                        Ok(Ok(())) => (),
                        Ok(Err(error)) => {
                            eprintln!("KV maintenance failed: {error}");
                            work.fence();
                            return;
                        }
                        Err(_) => {
                            work.fence();
                            return;
                        }
                    }
                }
            })?;
        Ok(Arc::new(Self {
            core,
            stop,
            worker: Some(worker),
        }))
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl Core {
    pub(super) fn check_health(&self) -> Result<()> {
        if self.fenced.load(Ordering::Acquire) {
            Err(Error::Poisoned)
        } else {
            Ok(())
        }
    }

    pub(super) fn fence(&self) {
        self.fenced.store(true, Ordering::Release)
    }

    pub(super) fn pin(
        &self,
        snapshot: &transaction::Snapshot,
    ) -> Result<tablet_storage::TabletRead> {
        self.check_health()?;
        Ok(self.instance.tablets().pin_read(DATASET, snapshot)?)
    }

    pub(super) fn maintain_once(&self) -> Result<()> {
        self.check_health()?;
        let floor = self.instance.transaction_engine().snapshot(None)?.version();
        if let Err(error) = self.instance.maintain(floor) {
            self.fence();
            return Err(error.into());
        }
        Ok(())
    }
}
