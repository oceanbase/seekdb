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

use std::{collections::VecDeque, io};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::thread::{self, JoinHandle};

use std::time::{Duration, Instant};

use variables::Key;
use engine_runtime::{Error, IndexBuildId, IndexBuildJob, IndexBuildProgress, Instance, Maintenance};

use crate::{
    rows::{FulltextBackfill, Table},
    session::QueryError,
};

pub(crate) struct Worker {
    stop: Sender<()>,
    thread: Option<JoinHandle<()>>,
}

impl Worker {
    pub(crate) fn start(instance: Arc<Instance>, config: Arc<variables::instance::Config>) -> io::Result<Self> {
        let (stop, receiver) = mpsc::channel();
        let mut recovery = IndexRecovery {
            jobs: instance.index_build_jobs()
                .map_err(|error| io::Error::other(format!("load index builds: {error:?}")))?
                .into_iter().map(|job| job.id).collect(),
        };
        let thread = thread::Builder::new()
            .name("storage-maintenance".to_owned())
            .spawn(move || {
                let mut maintenance = Maintenance::default();
                let mut last_recycled = 0;
                let interval = || Duration::from_millis(config.snapshot().effective.integer(Key::MAINTENANCE_INTERVAL_MS));
                let mut next_tick = Instant::now() + interval();
                loop {
                    let mut delay = next_tick.saturating_duration_since(Instant::now());
                    if !recovery.jobs.is_empty() {
                        delay = delay.min(Duration::from_millis(2));
                    }
                    if receiver.recv_timeout(delay) != Err(RecvTimeoutError::Timeout)
                        || crate::shutdown::requested()
                    {
                        break;
                    }
                    if Instant::now() >= next_tick {
                        recovery.enqueue_cancellations(&instance);
                        match tick(&instance, &mut maintenance) {
                            Ok(Some(report)) if report.recycled_through > last_recycled => {
                                last_recycled = report.recycled_through;
                                eprintln!("recycled WAL through {last_recycled}");
                            }
                            Ok(_) => {}
                            Err(error) => eprintln!("storage maintenance: {error:?}"),
                        }
                        next_tick = Instant::now() + interval();
                    }
                    recovery.step(&instance);
                }
            })?;
        Ok(Self {
            stop,
            thread: Some(thread),
        })
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

struct IndexRecovery {
    jobs: VecDeque<IndexBuildId>,
}

impl IndexRecovery {
    fn enqueue_cancellations(&mut self, instance: &Instance) {
        match instance.index_build_jobs() {
            Ok(jobs) => {
                for IndexBuildJob { id, cancelled } in jobs {
                    if cancelled && !self.jobs.contains(&id) {
                        self.jobs.push_back(id);
                    }
                }
            }
            Err(error) => eprintln!("load canceled index builds: {error:?}"),
        }
    }

    fn step(&mut self, instance: &Instance) {
        let Some(id) = self.jobs.pop_front() else {
            return;
        };
        match Self::advance(instance, id) {
            Ok(IndexBuildProgress::More | IndexBuildProgress::Cancelling)
            | Err(QueryError::Transaction(transaction::Error::Conflict)) => self.jobs.push_back(id),
            Ok(_) => (),
            Err(QueryError::Storage(error)) if matches!(*error, Error::IndexBuildCancelled) => (),
            Err(_) if crate::shutdown::requested() => (),
            Err(error) => {
                eprintln!("recover index build {id:?}: {error:?}");
                if let Err(error) = instance.cancel_index_build(id) {
                    eprintln!("cancel index build {id:?}: {error:?}");
                }
            }
        }
    }

    fn advance(instance: &Instance, id: IndexBuildId) -> Result<IndexBuildProgress, QueryError> {
        let mut check = || {
            if crate::shutdown::requested() {
                Err(io::Error::new(io::ErrorKind::Interrupted, "stopping index build recovery").into())
            } else {
                Ok(())
            }
        };
        let source = instance.index_build_source(id).map_err(QueryError::storage)?;
        let Some(source) = source else {
            return instance.step_index_build(id, &mut check, &mut |_, _, _, _| Err(QueryError::InvalidRow));
        };
        let table = Table::from_catalog(source.table)?;
        let backfill = FulltextBackfill::new(&table, &source.definition, Default::default())?;
        instance.step_index_build(id, &mut check, &mut |key, before, after, write| {
            backfill.project(key, before, after, write)
        })
    }
}

fn tick(
    instance: &Instance,
    maintenance: &mut Maintenance,
) -> Result<Option<engine_runtime::MaintenanceReport>, Error> {
    // The SQL service does not expose historical reads. Active snapshots
    // continue to pin their actual read versions in the transaction engine.
    let floor = instance
        .engine()
        .snapshot(None)
        .map_err(Error::Transaction)?
        .version();
    maintenance.tick(instance, floor)
}
