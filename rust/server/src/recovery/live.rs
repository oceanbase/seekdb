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

//! A configured job owns its provider calls. Shutdown cancels and joins it
//! before storage is released. SQL-only instances never start this thread.
use super::{
    db_error, invalid, objects, required, sync, Cut, History, Job, Packages, Provider, RowStore,
};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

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
fn pause(stop: &AtomicBool, ms: u64) -> bool {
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

// A workflow can return one bounded delay. It never receives a stream,
// credentials, an instance path, or the authority to change roles.
struct Schedule {
    provider: Provider,
    owner: u64,
    handle: u64,
}
impl Schedule {
    fn bind(config: Workflow, packages: &Packages) -> io::Result<Self> {
        if config.grant != "follow_delay" || fs::metadata(&config.module)?.len() > 8 << 20 {
            return Err(invalid("invalid scheduling grant"));
        }
        let bytes = fs::read(config.module)?;
        if format!("{:x}", Sha256::digest(&bytes)) != config.sha256 {
            return Err(invalid("workflow digest mismatch"));
        }
        let provider = required(packages.wasm)?;
        let mut schedule = Self {
            provider,
            owner: provider.request(1, &[])?,
            handle: 0,
        };
        let mut request = Vec::new();
        for field in [schedule.owner, 1, 0, config.export.len() as u64] {
            request.extend(field.to_be_bytes());
        }
        request.extend(config.export.as_bytes());
        request.extend(bytes);
        schedule.handle = provider.request(3, &request)?;
        Ok(schedule)
    }
    fn delay(&self, bytes: u64) -> io::Result<u64> {
        let fields = [
            self.owner.to_be_bytes(),
            self.handle.to_be_bytes(),
            (bytes as f64).to_be_bytes(),
        ];
        let ms = f64::from_bits(self.provider.request(4, &fields.concat())?);
        if !(100.0..=60_000.0).contains(&ms) {
            return Err(invalid("invalid workflow delay"));
        }
        Ok(ms as u64)
    }
}
impl Drop for Schedule {
    fn drop(&mut self) {
        let _ = self.provider.request(2, &self.owner.to_be_bytes());
    }
}

struct Link {
    rpc: Provider,
    protocol: Provider,
    config: Vec<u8>,
}
impl Link {
    fn open(packages: &Packages, path: &Path) -> io::Result<Self> {
        Ok(Self {
            rpc: required(packages.rpc)?,
            protocol: required(packages.replication)?,
            config: fs::read(path)?,
        })
    }
    fn encode(&self, cut: Option<Cut>, stream: &mut dyn Write) -> io::Result<()> {
        let bytes = match cut {
            None => vec![],
            Some(c) => serde_json::to_vec(&c)?,
        };
        self.protocol.call(1, &bytes, |code, b: &[u8], _, _| {
            if code != extension_api::WRITE {
                return Err(invalid("invalid protocol operation"));
            }
            stream.write_all(b)?;
            Ok(b.len() as u64)
        })?;
        Ok(())
    }
    fn source(
        &self,
        db: &RowStore,
        history: History,
        stop: &AtomicBool,
        ready: &mpsc::Sender<io::Result<()>>,
    ) -> io::Result<()> {
        self.rpc.call(
            1,
            &self.config,
            |op, b: &[u8], _, stream: &mut extension_api::Remote<'_>| match op {
                1 => {
                    let _ = ready.send(Ok(()));
                    Ok(0)
                }
                2 => self.protocol.call(2, b, |method, body: &[u8], _, _| {
                    let from = match method {
                        1 => None,
                        2 => Some(serde_json::from_slice(body)?),
                        _ => return Err(invalid("invalid fetch method")),
                    };
                    if cancelled(stop) {
                        return Err(invalid("source shutdown"));
                    }
                    objects::send(db, history, from, stream)?;
                    Ok(0)
                }),
                3 => Ok(cancelled(stop).into()),
                _ => Err(invalid("invalid source capability")),
            },
        )?;
        Ok(())
    }
}

pub(super) fn seed(
    packages: &Packages,
    path: &Path,
    install: impl FnOnce(&mut dyn io::Read) -> io::Result<Cut>,
) -> io::Result<Cut> {
    let link = Link::open(packages, path)?;
    let mut run = Some(install);
    let mut result = None;
    link.rpc.call(
        2,
        &link.config,
        |op, _, _, stream: &mut extension_api::Remote<'_>| {
            match op {
                4 => link.encode(None, stream)?,
                5 => {
                    result = Some(run.take().ok_or_else(|| invalid("duplicate seed"))?(
                        stream,
                    )?)
                }
                _ => return Err(invalid("invalid seed operation")),
            }
            Ok(0)
        },
    )?;
    result.ok_or_else(|| invalid("missing seed image"))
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

struct Follower {
    link: Link,
    db: RowStore,
    history: History,
    data: PathBuf,
    interval: u64,
    schedule: Option<Schedule>,
}
impl Follower {
    fn run(&self, stop: &AtomicBool) -> io::Result<()> {
        let mut delay = 0;
        let mut checkpoint = Instant::now();
        let mut changed = 0_u64;
        let mut fatal = None;
        self.link.protocol.call(
            3,
            &[],
            |cmd, b: &[u8], _, notice: &mut extension_api::Remote<'_>| {
                if cmd == 4 {
                    if fatal.is_some() {
                        return Ok(1);
                    }
                    return Ok(
                        pause(stop, u64::from_be_bytes(b.try_into().map_err(db_error)?)).into(),
                    );
                }
                if cmd != 3 {
                    return Err(invalid("invalid follow operation"));
                }
                if cancelled(stop) {
                    return Ok(0);
                }
                let mut next = None;
                let result = self.link.rpc.call(
                    2,
                    &self.link.config,
                    |op, _, _, stream: &mut extension_api::Remote<'_>| match op {
                        4 => {
                            if changed >= 128 << 20 {
                                self.db.checkpoint().map_err(db_error)?;
                                changed = 0;
                                checkpoint = Instant::now();
                            }
                            if pause(stop, delay) {
                                return Ok(0);
                            }
                            let start = Cut {
                                history: self.history,
                                position: self.db.physical_position().map_err(db_error)?,
                            };
                            self.link.encode(Some(start), stream)?;
                            next = Some(start);
                            Ok(1)
                        }
                        5 => {
                            let start =
                                next.take().ok_or_else(|| invalid("unexpected response"))?;
                            let end = objects::receive(stream, Some(start), |input| {
                                self.db.follow_wal(input).map_err(db_error)
                            })?;
                            let bytes = end.position[0] - start.position[0];
                            changed = changed.saturating_add(bytes);
                            if changed >= 16 << 20
                                || (changed != 0 && checkpoint.elapsed() >= Duration::from_secs(30))
                            {
                                match self.db.checkpoint() {
                                    Ok(_) => {
                                        changed = 0;
                                        checkpoint = Instant::now();
                                    }
                                    Err(error) => {
                                        tracing::warn!(?error, "follower checkpoint deferred");
                                        if changed >= 128 << 20 {
                                            return Err(invalid(
                                                "checkpoint backlog limit reached",
                                            ));
                                        }
                                    }
                                }
                            }
                            delay = if let Some(workflow) = &self.schedule {
                                workflow
                                    .delay(bytes)
                                    .inspect_err(|e| fatal = Some(e.to_string()))?
                            } else {
                                self.interval
                            };
                            progress(&self.data, &self.db, None)?;
                            notice.call(1, &[], extension_api::reject)?;
                            Ok(0)
                        }
                        _ => Err(invalid("invalid follow channel")),
                    },
                );
                if let Err(e) = &result {
                    let _ = progress(&self.data, &self.db, Some(&e.to_string()));
                    tracing::warn!(%e,"physical replication paused");
                }
                result
            },
        )?;
        if let Some(message) = fatal {
            return Err(io::Error::other(message));
        }
        Ok(())
    }
}

fn archive(
    db: &RowStore,
    history: History,
    provider: Provider,
    path: &Path,
    interval: u64,
    stop: &AtomicBool,
) -> io::Result<()> {
    let base = path.join("base");
    let mut cut = objects::object(provider, &base, 1, |w| objects::send(db, history, None, w))?;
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
            cut = objects::object(provider, &path.join(&name), 1, |w| {
                objects::send(db, history, Some(cut), w)
            })?;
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
                        Link::open(&packages, &rpc)?.source(&db, history, &flag, &ready)
                    }
                    Job::Follow {
                        rpc,
                        interval_ms,
                        workflow,
                    } => {
                        let link = Link::open(&packages, &rpc)?;
                        link.rpc.request(3, &link.config)?;
                        let schedule =
                            workflow.map(|w| Schedule::bind(w, &packages)).transpose()?;
                        let worker = Follower {
                            db,
                            link,
                            history,
                            data,
                            interval: interval_ms,
                            schedule,
                        };
                        let _ = ready.send(Ok(()));
                        worker.run(&flag)
                    }
                    Job::ContinuousArchive {
                        directory,
                        interval_ms,
                    } => {
                        let provider = required(packages.backup)?;
                        fs::create_dir(&directory)?;
                        let _ = ready.send(Ok(()));
                        archive(&db, history, provider, &directory, interval_ms, &flag)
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
