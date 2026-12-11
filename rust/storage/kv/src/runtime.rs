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

//! Own the private WAL, transaction service and maintenance worker for one store.

use std::{
    collections::BTreeMap,
    fs::{self, OpenOptions},
    io,
    num::NonZeroUsize,
    ops::Deref,
    path::Path,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Condvar, Mutex, RwLock,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use file_io::{DirectoryDurability, DirectorySyncSummary, ExclusiveFile};
use transaction::{Engine, PhysicalReadLease, Recovery, Snapshot, TabletPublication, Transaction};
use wal::{BaseInfo, Next, SegmentSize, Stream};

use crate::{
    disk::{Disk, View, DATASET, DATA_FILE, MANIFEST},
    Error, Result,
};

const FLUSH_BYTES: usize = 256 * 1024;
// An older writer can hold the freeze cut open. Reject additional writers
// once committed work waiting behind it exceeds the normal flush budget.
const BACKLOG_LIMIT: usize = 16 * 1024 * 1024;
const IDLE_FLUSH: Duration = Duration::from_secs(10);
type ReadPin = (Snapshot, PhysicalReadLease, Arc<View>);

pub(super) struct Runtime {
    core: Arc<Core>,
    worker: Option<JoinHandle<()>>,
}

pub(super) struct Core {
    pub(super) engine: Engine,
    wal: Stream,
    // Only the maintenance worker mutates on-disk metadata. Readers briefly
    // hold this separate view lock while registering their engine overlay.
    storage: Mutex<Disk>,
    published: RwLock<Arc<View>>,
    checkpoint_lsn: AtomicU64,
    scheduling: Mutex<Scheduling>,
    wake: Condvar,
    fenced: AtomicBool,
    // Release the exclusive store claim after the engine and storage resources.
    _lock: ExclusiveFile,
}

#[derive(Default)]
struct Scheduling {
    writers: usize,
    maintaining: bool,
    stop: bool,
    dirty_bytes: usize,
    awaiting_eviction: usize,
    due: Option<Instant>,
}

pub(super) struct WriterGuard<'a>(&'a Core);

impl Drop for WriterGuard<'_> {
    fn drop(&mut self) {
        let mut state = self.0.scheduling.lock().unwrap();
        state.writers -= 1;
        if state.writers == 0 {
            // A rolled back transaction may also leave WAL to checkpoint.
            if state.due.is_none()
                && self.0.wal.recovery_bounds().is_ok_and(|wal| {
                    wal.durable_end_lsn != self.0.checkpoint_lsn.load(Ordering::Acquire)
                })
            {
                state.due = Some(Instant::now() + IDLE_FLUSH);
            }
            self.0.wake.notify_all();
        }
    }
}

impl Deref for Runtime {
    type Target = Core;
    fn deref(&self) -> &Core {
        &self.core
    }
}

impl Runtime {
    pub(super) fn open(
        dir: &Path,
        allow_create: bool,
        durability: DirectoryDurability,
        summary: &mut DirectorySyncSummary,
    ) -> Result<Arc<Self>> {
        if allow_create {
            create_directory(dir, durability, summary)?;
        }
        // Keep background publication and WAL replay on the originally opened
        // directory even if the caller later changes its working directory.
        let absolute = dir.canonicalize()?;
        let dir = absolute.as_path();
        let lock_file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(allow_create)
            .truncate(false)
            .open(dir.join("lock"))?;
        let lock = ExclusiveFile::try_new(lock_file).map_err(|err| {
            if err.kind() == io::ErrorKind::WouldBlock {
                Error::Busy
            } else {
                Error::Io(err)
            }
        })?;
        let has_manifest = dir.join(MANIFEST).try_exists()?;
        let wal_path = dir.join("wal");
        let wal = if has_manifest {
            // The WAL may contain durable changes newer than the selected manifest.
            Stream::open(&wal_path)?
        } else {
            if !allow_create {
                return Err(io::Error::from(io::ErrorKind::NotFound).into());
            }
            if dir.join("data").try_exists()? || !Stream::is_pristine_bootstrap(&wal_path)? {
                return Err(Error::Corrupt("missing KV manifest for existing data"));
            }
            let stream = if wal_path.try_exists()? || dir.join(DATA_FILE).try_exists()? {
                // The WAL directory was durably installed before creating the
                // data file. Its loss must never initialize a fresh log.
                Stream::open(&wal_path)?
            } else {
                bootstrap_wal(dir, &wal_path)?
            };
            sync_directory(dir, durability, summary)?;
            stream
        };
        let (disk, image) = Disk::open(dir, !has_manifest, durability, summary)?;
        sync_directory(dir, durability, summary)?;
        let coverage = disk.view().coverage();
        let (engine, checkpoint_lsn) = recover(&wal, image.as_deref(), coverage)?;
        let mut state = Scheduling::default();
        if wal.recovery_bounds()?.durable_end_lsn > checkpoint_lsn {
            state.due = Some(Instant::now() + IDLE_FLUSH);
        }
        let core = Arc::new(Core {
            engine,
            wal,
            published: RwLock::new(disk.view()),
            storage: Mutex::new(disk),
            checkpoint_lsn: AtomicU64::new(checkpoint_lsn),
            scheduling: Mutex::new(state),
            wake: Condvar::new(),
            fenced: AtomicBool::new(false),
            _lock: lock,
        });
        let work = core.clone();
        let worker = thread::Builder::new()
            .name("kv-maintenance".into())
            .spawn(move || {
                // A panic during a maintenance pass must wake blocked writers.
                if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| work.run())).is_err() {
                    work.fence();
                }
            })?;
        Ok(Arc::new(Self {
            core,
            worker: Some(worker),
        }))
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        {
            let mut state = self.scheduling.lock().unwrap();
            state.stop = true;
            self.wake.notify_all();
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        // The transaction intake worker holds another WAL handle. Join any
        // log appender before releasing the exclusive data-directory lock.
        let _ = self.wal.close();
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
        let _state = self
            .scheduling
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.fenced.store(true, Ordering::Release);
        self.wake.notify_all();
    }

    pub(super) fn enter_writer(&self) -> Result<WriterGuard<'_>> {
        let state = self.scheduling.lock().unwrap();
        let mut state = self
            .wake
            .wait_while(state, |s| {
                let due = s
                    .due
                    .is_some_and(|time| time <= Instant::now() || s.dirty_bytes >= FLUSH_BYTES);
                (s.maintaining || (s.writers == 0 && due)) && !self.fenced.load(Ordering::Acquire)
            })
            .unwrap();
        self.check_health()?;
        if state.dirty_bytes.saturating_add(state.awaiting_eviction) >= BACKLOG_LIMIT {
            return Err(Error::Conflict);
        }
        state.writers += 1;
        Ok(WriterGuard(self))
    }

    pub(super) fn committed(&self, bytes: usize) {
        let mut state = self.scheduling.lock().unwrap();
        state.dirty_bytes = state.dirty_bytes.saturating_add(bytes);
        state.due.get_or_insert_with(|| Instant::now() + IDLE_FLUSH);
        if state.dirty_bytes >= FLUSH_BYTES && state.writers == 0 {
            self.wake.notify_one();
        }
    }

    pub(super) fn pin(&self, tx: Option<&Transaction>) -> Result<ReadPin> {
        let snapshot = self.engine.snapshot(tx)?;
        let (lease, view) = self.pin_snapshot(&snapshot)?;
        Ok((snapshot, lease, view))
    }

    pub(super) fn pin_snapshot(
        &self,
        snapshot: &Snapshot,
    ) -> Result<(PhysicalReadLease, Arc<View>)> {
        let view = self.published.read().map_err(|_| Error::Poisoned)?;
        self.check_health()?;
        let lease = snapshot.pin_physical(DATASET, view.coverage())?;
        Ok((lease, Arc::clone(&view)))
    }

    fn run(&self) {
        let mut state = self.scheduling.lock().unwrap();
        loop {
            if state.stop || self.fenced.load(Ordering::Acquire) {
                return;
            }
            if state.writers != 0 || state.maintaining || state.due.is_none() {
                state = self.wake.wait(state).unwrap();
                continue;
            }
            let delay = state.due.unwrap().saturating_duration_since(Instant::now());
            if state.dirty_bytes < FLUSH_BYTES && !delay.is_zero() {
                (state, _) = self.wake.wait_timeout(state, delay).unwrap();
                continue;
            }
            state.maintaining = true;
            state.due = None;
            state.dirty_bytes = 0;
            drop(state);
            let result = self.flush();
            state = self.finish_pass(result);
        }
    }

    fn finish_pass(&self, result: Result<usize>) -> std::sync::MutexGuard<'_, Scheduling> {
        let mut state = self.scheduling.lock().unwrap();
        state.maintaining = false;
        match result {
            // Old read handles can keep row images alive after publication.
            Ok(retained) => {
                state.awaiting_eviction = retained;
                if retained != 0 {
                    state.due = Some(Instant::now() + IDLE_FLUSH);
                }
            }
            Err(error) => {
                eprintln!("KV storage maintenance failed: {error}");
                self.fenced.store(true, Ordering::Release);
            }
        }
        self.wake.notify_all();
        state
    }

    #[cfg(test)]
    pub(super) fn maintenance_disk_guard(&self) -> impl Drop + '_ {
        self.storage.lock().unwrap()
    }

    #[cfg(test)]
    pub(super) fn maintain(&self) -> Result<()> {
        let state = self.scheduling.lock().unwrap();
        let mut state = self
            .wake
            .wait_while(state, |s| {
                (s.writers != 0 || s.maintaining) && !self.fenced.load(Ordering::Acquire)
            })
            .unwrap();
        self.check_health()?;
        state.maintaining = true;
        state.due = None;
        state.dirty_bytes = 0;
        drop(state);
        let result = self.flush();
        drop(self.finish_pass(result));
        self.check_health()
    }

    fn flush(&self) -> Result<usize> {
        let mut storage = self.storage.lock().map_err(|_| Error::Poisoned)?;
        self.check_health()?;
        let applied = self.engine.applied_wal_position(0)?;
        let budget = NonZeroUsize::new(256).unwrap();
        let mut coverage = storage.view().coverage();
        let lower = coverage.map_or(0, |root| root.through);
        if lower < applied.prev_scn {
            let (boundary, rows) = self
                .engine
                .freeze_committed_tablet(DATASET, lower)?
                .into_rows();
            coverage = Some(storage.publish(
                &boundary,
                rows,
                self.engine.reader().oldest_readable_version()?,
            )?);
            // Every reader admitted on the superseded view has registered its
            // lease before this swap completes. Eviction can now test those pins.
            let old = {
                let mut view = self.published.write().map_err(|_| Error::Poisoned)?;
                std::mem::replace(&mut *view, storage.view())
            };
            drop(old);
        }
        let mut removed = 0;
        if let Some(root) = coverage {
            loop {
                let (count, more) = self.engine.evict_installed_history(root, budget)?;
                removed += count;
                if !more {
                    break;
                }
            }
        }
        if applied.curr_lsn > self.checkpoint_lsn.load(Ordering::Relaxed) || removed != 0 {
            let recycle = self.wal.checkpoint_recycle_boundary()?;
            let installed = coverage
                .map(|root| (DATASET, root))
                .into_iter()
                .collect::<BTreeMap<_, _>>();
            let checkpoint = self.engine.checkpoint_with_publications(&installed)?;
            storage.checkpoint(checkpoint.bytes())?;
            self.engine.acknowledge_checkpoint(&checkpoint)?;
            recycle.advance()?;
            self.checkpoint_lsn
                .store(checkpoint.replay_lsn(), Ordering::Release);
        }
        Ok(self.engine.reader().retained_row_bytes())
    }
}

fn recover(
    wal: &Stream,
    image: Option<&[u8]>,
    coverage: Option<TabletPublication>,
) -> Result<(Engine, u64)> {
    let bounds = wal.recovery_bounds()?;
    if let Some(root) = coverage {
        let matches = if root.replay_lsn < bounds.retained_lsn {
            root.through <= wal.base_info(bounds.retained_lsn)?.prev_scn
        } else {
            wal.replay_boundary(root.replay_lsn)?
                .is_some_and(|position| position.prev_scn == root.through)
        };
        if !matches
            || root.replay_lsn > bounds.durable_end_lsn
            || root.through > bounds.durable_end_scn
        {
            return Err(Error::Corrupt("SSTable coverage disagrees with the KV WAL"));
        }
    }
    let mut recovery = Recovery::open(wal.clone(), image)?;
    recovery.validate_physical_coverage(coverage.as_slice())?;
    let start = recovery.checkpoint_lsn();
    let mut cursor = wal.cursor(start, false);
    loop {
        match cursor.next(bounds.durable_end_scn)? {
            Next::Entry if cursor.end_lsn() <= bounds.durable_end_lsn => {
                recovery.apply_record(cursor.lsn(), cursor.scn(), cursor.payload())?
            }
            Next::End => break,
            _ => return Err(Error::Corrupt("incomplete KV WAL replay")),
        }
    }
    recovery.seal(bounds.durable_end_lsn)?;
    let engine = recovery.promote()?;
    if let Some(root) = coverage {
        let budget = NonZeroUsize::new(256).unwrap();
        while engine.evict_installed_history(root, budget)?.1 {}
    }
    Ok((engine, start))
}

fn bootstrap_wal(dir: &Path, destination: &Path) -> Result<Stream> {
    // The staging directory holds only the WAL manifest until first publication.
    // A torn first header can be discarded without touching any selected data.
    let staged = dir.join("wal.init");
    match fs::create_dir(&staged) {
        Ok(()) => (),
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
            if !fs::symlink_metadata(&staged)?.is_dir() {
                return Err(Error::Corrupt("invalid KV WAL staging directory"));
            }
            for entry in fs::read_dir(&staged)? {
                let entry = entry?;
                if entry.file_name() != "manifest" || !entry.file_type()?.is_file() {
                    return Err(Error::Corrupt(
                        "unexpected file in KV WAL staging directory",
                    ));
                }
            }
            let manifest = staged.join("manifest");
            if manifest.try_exists()? {
                fs::remove_file(manifest)?;
            }
        }
        Err(err) => return Err(err.into()),
    }
    drop(Stream::create_with_segment_size(
        &staged,
        BaseInfo::ORIGIN,
        0,
        SegmentSize::Small,
    )?);
    file_io::publish_file(&staged, destination)?;
    Ok(Stream::open(destination)?)
}

fn sync_directory(
    path: &Path,
    durability: DirectoryDurability,
    summary: &mut DirectorySyncSummary,
) -> Result<()> {
    durability
        .sync_directory(path, summary)
        .map_err(|source| Error::DirectorySync {
            path: path.to_owned(),
            source,
        })
}

fn create_directory(
    dir: &Path,
    durability: DirectoryDurability,
    summary: &mut DirectorySyncSummary,
) -> Result<()> {
    let parent = |path: &Path| {
        path.parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."))
            .to_path_buf()
    };
    let mut missing = Vec::new();
    let mut existing = dir.to_path_buf();
    while !existing.try_exists()? {
        missing.push(existing.clone());
        existing = parent(&existing);
    }
    sync_directory(&parent(&existing), durability, summary)?;
    for path in missing.iter().rev() {
        match fs::create_dir(path) {
            Ok(()) => (),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => (),
            Err(err) => return Err(err.into()),
        }
        sync_directory(&parent(path), durability, summary)?;
    }
    Ok(())
}
