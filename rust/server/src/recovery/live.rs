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

//! A configured job owns its component invocations. Shutdown cancels and joins it
//! before storage is released. SQL-only instances never start this thread.
use super::{
    backup, db_error, invalid, plugins, replication, sync, Cut, History, Job, Packages, RowStore,
};
use rpc_transport::Client;
use serde::Deserialize;
use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use wasm_runtime::{Execution, Output};

pub(crate) struct Worker {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

fn cancelled(stop: &AtomicBool) -> bool {
    stop.load(Ordering::Acquire) || crate::shutdown::requested()
}
pub(super) fn pause(stop: &AtomicBool, ms: u64) -> bool {
    let end = Instant::now() + Duration::from_millis(ms);
    while !cancelled(stop) {
        let remaining = end.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return false;
        }
        thread::sleep(remaining.min(Duration::from_millis(100)));
    }
    true
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Workflow {
    module: PathBuf,
    sha256: String,
    export: String,
    grant: String,
}

impl Workflow {
    fn bind(self, packages: &Packages) -> io::Result<Execution> {
        if self.grant != "follow_delay" {
            return Err(invalid("invalid scheduling grant"));
        }
        let bytes = plugins::read(&self.module, &self.sha256)?;
        packages
            .runtime
            .bind(&bytes, &self.export, 1, false)
            .map_err(plugins::failure)
    }
}

fn delay(workflow: &mut Option<Execution>, bytes: u64, default: u64) -> io::Result<u64> {
    let Some(workflow) = workflow else {
        return Ok(default);
    };
    match workflow
        .invoke([Some(bytes as f64)].into_iter())
        .map_err(plugins::failure)?
    {
        Output::Double(ms) if (100.0..=60_000.0).contains(&ms) => Ok(ms as u64),
        _ => Err(invalid("workflow returned invalid delay")),
    }
}

fn progress(data: &Path, db: &RowStore, error: Option<&str>) -> io::Result<()> {
    let durable = db.physical_position().map_err(db_error)?;
    let (applied, readable) = db.applied_position().map_err(db_error)?;
    let mut temp = tempfile::NamedTempFile::new_in(data)?;
    serde_json::to_writer(
        &mut temp,
        &serde_json::json!({"durable_lsn":durable[0],"applied_lsn":applied,"readable_scn":readable,"error":error}),
    )?;
    temp.persist(data.join("follow.json"))
        .map_err(|e| e.error)?;
    Ok(())
}

struct Follower<'a> {
    program: &'a replication::Program,
    db: RowStore,
    history: History,
    data: PathBuf,
    interval: u64,
    workflow: Option<Execution>,
    config: Vec<u8>,
}

impl Follower<'_> {
    fn run(mut self, stop: &Arc<AtomicBool>, client: Client) -> io::Result<()> {
        let mut connection = Some(client);
        let mut failures = 0_u32;
        let mut pending = 0_u64;
        let mut checkpoint = Instant::now();
        let mut next = self.interval;
        while !cancelled(stop) {
            // Even a custom scheduling policy cannot bypass this bound.
            if pending < 128 << 20 {
                let start = Cut {
                    history: self.history,
                    position: self.db.physical_position().map_err(db_error)?,
                };
                let client = match connection.take() {
                    Some(client) => client,
                    None => Client::open(&self.config)?,
                };
                let result = self.program.pull(
                    client,
                    replication::Destination::Follow(self.db.clone(), start),
                );
                // A disconnected response may have installed a complete prefix.
                let current = self.db.physical_position().map_err(db_error)?;
                let bytes = current[0]
                    .checked_sub(start.position[0])
                    .ok_or_else(|| invalid("regressed WAL"))?;
                pending = pending.saturating_add(bytes);
                match result {
                    Ok((client, cut)) => {
                        if cut.position != current {
                            return Err(invalid("inconsistent replication progress"));
                        }
                        connection = Some(client);
                        failures = 0;
                        next = delay(&mut self.workflow, bytes, self.interval)?;
                        progress(&self.data, &self.db, None)?;
                    }
                    Err(e) => {
                        failures = failures.saturating_add(1);
                        progress(&self.data, &self.db, Some(&e.to_string()))?;
                        tracing::warn!(%e,"physical replication paused");
                    }
                }
            } else {
                progress(
                    &self.data,
                    &self.db,
                    Some("checkpoint backlog limit reached"),
                )?;
            }
            let (stopped, flushed) = self.program.schedule(
                &self.db,
                stop,
                next,
                failures,
                pending,
                checkpoint.elapsed().as_millis() as u64,
            )?;
            if stopped {
                break;
            }
            if flushed {
                pending = 0;
                checkpoint = Instant::now()
            }
        }
        Ok(())
    }
}

fn archive(
    db: &RowStore,
    history: History,
    program: &backup::Program,
    path: &Path,
    interval: u64,
    stop: &AtomicBool,
) -> io::Result<()> {
    let base = path.join("base");
    let mut cut = program.save(db, history, None, &base)?;
    let mut entries = vec![("base".to_owned(), cut)];
    loop {
        let mut temp = tempfile::NamedTempFile::new_in(path)?;
        serde_json::to_writer(&mut temp, &entries)?;
        temp.as_file().sync_all()?;
        temp.persist(path.join("catalog.json"))
            .map_err(|e| e.error)?;
        sync(path)?;
        while !pause(stop, interval) {
            if db.physical_position().map_err(db_error)? == cut.position {
                continue;
            }
            let name = format!("wal-{:016x}", cut.position[0]);
            cut = program.save(db, history, Some(cut), &path.join(&name))?;
            entries.push((name, cut));
            break;
        }
        if cancelled(stop) {
            return Ok(());
        }
    }
}

pub(super) fn start(
    job: Job,
    db: RowStore,
    data: PathBuf,
    history: History,
    packages: Packages,
) -> io::Result<Option<Worker>> {
    if matches!(job, Job::Serve) {
        return Ok(None);
    }
    let stop = Arc::new(AtomicBool::new(false));
    let flag = stop.clone();
    let (ready, receiver) = mpsc::channel();
    let thread = thread::Builder::new()
        .name("physical-transfer".into())
        .spawn(move || {
            let result = (|| -> io::Result<()> {
                match job {
                    Job::Source { rpc } => {
                        let program = packages.replication()?;
                        rpc_transport::serve(
                            &fs::read(rpc)?,
                            || {
                                let _ = ready.send(Ok(()));
                            },
                            || cancelled(&flag),
                            |header, reply| program.serve(&db, history, header, reply),
                        )
                    }
                    Job::Follow {
                        rpc,
                        interval_ms,
                        workflow,
                    } => {
                        let config = fs::read(rpc)?;
                        let client = Client::open(&config)?;
                        let program = packages.replication()?;
                        let workflow = workflow.map(|s| s.bind(&packages)).transpose()?;
                        let worker = Follower {
                            program,
                            db: db.clone(),
                            history,
                            data: data.clone(),
                            interval: interval_ms,
                            workflow,
                            config,
                        };
                        let _ = ready.send(Ok(()));
                        worker.run(&flag, client).inspect_err(|e| {
                            let _ = progress(&data, &db, Some(&e.to_string()));
                        })
                    }
                    Job::ContinuousArchive {
                        directory,
                        interval_ms,
                    } => {
                        let program = packages.backup()?;
                        fs::create_dir(&directory)?;
                        let _ = ready.send(Ok(()));
                        archive(&db, history, program, &directory, interval_ms, &flag)
                    }
                    _ => Err(invalid("unsupported background job")),
                }
            })();
            if let Err(e) = result {
                tracing::error!(%e,"physical transfer stopped");
                let _ = ready.send(Err(e));
            }
        })?;
    let worker = Worker {
        stop,
        thread: Some(thread),
    };
    receiver
        .recv_timeout(Duration::from_secs(30))
        .map_err(db_error)??;
    Ok(Some(worker))
}
