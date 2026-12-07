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

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock, RwLockReadGuard};
use std::time::Instant;

use tokio::runtime::{Builder, Runtime};

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct FileId(u64);

// IDs remain unique when an embedded instance is torn down and reopened.
static NEXT_FILE_ID: AtomicU64 = AtomicU64::new(0);

impl FileId {
    pub fn from_raw(id: u64) -> Self {
        Self(id)
    }

    pub fn as_raw(self) -> u64 {
        self.0
    }
}

#[derive(Debug)]
pub enum Error {
    Invalid,
    Closed,
    Sealed,
    Busy,
    End,
    Timeout,
    Canceled,
    DiskQuota,
    DiskFull,
    BufferQuota,
    Io(io::Error),
}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

type Result<T> = std::result::Result<T, Error>;

const WRITE_BUFFER_SIZE: usize = 1024 * 1024;
const WRITE_BUFFER_LIMIT: u64 = 16 * 1024 * 1024;

pub struct Options {
    pub segment_size: u64,
    pub disk_limit: u64,
    pub buffer_limit: u64,
    pub max_requests: u64,
    pub workers: usize,
    pub min_free_space: u64,
}

struct Quota {
    used: AtomicU64,
    limit: AtomicU64,
    available: Option<(Mutex<u64>, Condvar)>,
}

impl Quota {
    fn new(limit: u64) -> Self {
        Self {
            used: AtomicU64::new(0),
            limit: AtomicU64::new(limit),
            available: None,
        }
    }

    fn notifying(limit: u64) -> Self {
        Self {
            available: Some((Mutex::new(0), Condvar::new())),
            ..Self::new(limit)
        }
    }

    fn notify(&self) {
        if let Some((lock, ready)) = &self.available {
            let mut generation = lock.lock().unwrap();
            *generation = generation.wrapping_add(1);
            ready.notify_all();
        }
    }

    fn generation(&self) -> u64 {
        *self.available.as_ref().unwrap().0.lock().unwrap()
    }

    fn wait_for(&self, generation: u64, amount: u64, deadline: Instant, closed: &AtomicBool) {
        let (lock, ready) = self.available.as_ref().unwrap();
        let guard = lock.lock().unwrap();
        let remaining = deadline.saturating_duration_since(Instant::now());
        drop(
            ready
                .wait_timeout_while(guard, remaining, |current| {
                    *current == generation
                        && self
                            .limit
                            .load(Ordering::Acquire)
                            .saturating_sub(self.used())
                            < amount
                        && !closed.load(Ordering::Acquire)
                })
                .unwrap(),
        );
    }

    fn reserve(&self, bytes: u64) -> bool {
        self.used
            .try_update(Ordering::AcqRel, Ordering::Acquire, |used| {
                used.checked_add(bytes)
                    .filter(|&next| next <= self.limit.load(Ordering::Acquire))
            })
            .is_ok()
    }

    fn release(&self, bytes: u64) {
        self.used.fetch_sub(bytes, Ordering::AcqRel);
        self.notify();
    }

    fn used(&self) -> u64 {
        self.used.load(Ordering::Acquire)
    }
}

struct Charge {
    quota: Arc<Quota>,
    amount: u64,
}

impl Drop for Charge {
    fn drop(&mut self) {
        self.quota.release(self.amount);
    }
}

const MAX_RETAINED_SEGMENT_FILES: u64 = 64;

struct Directory {
    path: PathBuf,
    _lock: file_io::ExclusiveFile,
    disk: Quota,
    retained_files: Quota,
    min_free_space: u64,
}

impl Drop for Directory {
    fn drop(&mut self) {
        // If removal fails, the next owner of the lock retries on startup.
        let _ = fs::remove_dir_all(&self.path);
    }
}

struct Segment {
    path: PathBuf,
    directory: Arc<Directory>,
    charged: AtomicU64,
    file: Mutex<Option<File>>,
}

impl Segment {
    fn with_file<T>(&self, create: bool, io: impl FnOnce(&File) -> io::Result<T>) -> io::Result<T> {
        let mut retained = self.file.lock().unwrap();
        if let Some(file) = retained.as_ref() {
            return io(file);
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(create)
            .truncate(false)
            .open(&self.path)?;
        if self.directory.retained_files.reserve(1) {
            // Keep operations serialized on the retained handle, including platforms
            // whose positioned operations also update the file cursor.
            io(retained.insert(file))
        } else {
            drop(retained);
            io(&file)
        }
    }

    fn rollback_to(&self, len: u64) {
        let charged = self.charged.load(Ordering::Relaxed);
        if charged <= len {
            return;
        }
        let truncated = self.with_file(false, |file| {
            if file.metadata()?.len() > len {
                file.set_len(len)?;
            }
            Ok(())
        });
        if truncated.is_ok()
            || truncated.is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
        {
            self.charged.store(len, Ordering::Relaxed);
            self.directory.disk.release(charged - len);
        }
    }
}

impl Drop for Segment {
    fn drop(&mut self) {
        if let Some(file) = self.file.get_mut().unwrap().take() {
            drop(file);
            self.directory.retained_files.release(1);
        }
        // Keep the charge when deletion fails. The directory owner will retry.
        match fs::remove_file(&self.path) {
            Ok(()) => self
                .directory
                .disk
                .release(self.charged.load(Ordering::Relaxed)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                self.directory
                    .disk
                    .release(self.charged.load(Ordering::Relaxed));
            }
            Err(_) => (),
        }
    }
}

const READ_CACHE_ENTRIES: usize = 4;
const MIN_CACHED_READ: usize = 128 * 1024;
const MAX_CACHED_READ: usize = 512 * 1024;

struct CachedRead {
    offset: u64,
    data: Arc<Buffer>,
}

struct Tail {
    start: u64,
    data: Arc<Buffer>,
}

impl Tail {
    fn end(&self) -> u64 {
        self.start + self.data.bytes.len() as u64
    }
}

enum Flush {
    Pending(Tail),
    Failed(Option<Tail>, FlushError),
}

enum FlushError {
    DiskFull,
    Io(io::Error),
}

impl FlushError {
    fn snapshot(&self) -> Error {
        match self {
            Self::DiskFull => Error::DiskFull,
            Self::Io(error) => Error::Io(
                error
                    .raw_os_error()
                    .map_or_else(|| error.kind().into(), io::Error::from_raw_os_error),
            ),
        }
    }
}

impl Flush {
    fn tail(&self) -> Option<&Tail> {
        match self {
            Self::Pending(tail) => Some(tail),
            Self::Failed(tail, _) => tail.as_ref(),
        }
    }
}

#[derive(Default)]
struct FileState {
    tail: Option<Tail>,
    flush: Option<Flush>,
    rollback: bool,
    segments: BTreeMap<u64, Arc<Segment>>,
    read_cache: VecDeque<CachedRead>,
    end: u64,
    prefix: u64,
    cursor: u64,
    appending: bool,
    sealed: bool,
    writes: u64,
    reads: u64,
    read_bytes: u64,
}

impl FileState {
    fn oldest_tail(&self) -> Option<&Tail> {
        self.flush.as_ref().and_then(Flush::tail)
    }

    fn memory_start(&self, fallback: u64) -> u64 {
        self.oldest_tail()
            .or(self.tail.as_ref())
            .map_or(fallback, |tail| tail.start)
    }

    fn flush_status(&self) -> Result<()> {
        match self.flush.as_ref() {
            Some(Flush::Failed(_, error)) => Err(error.snapshot()),
            _ => Ok(()),
        }
    }

    fn flush_pending(&self) -> bool {
        matches!(self.flush, Some(Flush::Pending(_)))
    }

    fn lookup_read(&mut self, offset: u64, len: usize) -> Option<Arc<Buffer>> {
        let index = self
            .read_cache
            .iter()
            .position(|entry| entry.offset == offset && entry.data.bytes.len() == len)?;
        let entry = self.read_cache.remove(index).unwrap();
        let data = entry.data.clone();
        self.read_cache.push_back(entry);
        Some(data)
    }

    fn cache_read(&mut self, offset: u64, bytes: &[u8], quota: &Arc<Quota>) {
        if offset < self.prefix || self.lookup_read(offset, bytes.len()).is_some() {
            return;
        }
        if self.read_cache.len() == READ_CACHE_ENTRIES {
            self.read_cache.pop_front();
        }
        if let Ok(mut data) = Buffer::new(quota, bytes.len()) {
            data.bytes.extend_from_slice(bytes);
            self.read_cache.push_back(CachedRead {
                offset,
                data: Arc::new(data),
            });
        }
    }
}

struct SpillFile {
    id: FileId,
    group: i64,
    state: Mutex<FileState>,
    flushed: Condvar,
    closed: AtomicBool,
}

impl SpillFile {
    // Reservation covers published bytes and the one append currently being staged.
    fn reserve_append(
        &self,
        state: &mut FileState,
        end: u64,
        segment_size: u64,
        directory: &Arc<Directory>,
    ) -> Result<()> {
        let start = state.end;
        let first = start / segment_size;
        let last = (end - 1) / segment_size;
        let charged = state
            .segments
            .get(&first)
            .map_or(0, |segment| segment.charged.load(Ordering::Relaxed));
        let reserve = (end - first * segment_size).saturating_sub(charged);
        if !directory.disk.reserve(reserve) {
            return Err(Error::DiskQuota);
        }
        for index in first..=last {
            let segment = state.segments.entry(index).or_insert_with(|| {
                Arc::new(Segment {
                    path: directory.path.join(format!("{}-{index}", self.id.0)),
                    directory: directory.clone(),
                    charged: AtomicU64::new(0),
                    file: Mutex::new(None),
                })
            });
            let next = (end - index * segment_size).min(segment_size);
            segment.charged.fetch_max(next, Ordering::Relaxed);
        }
        Ok(())
    }

    fn complete_rollback(&self, end: u64, segment_size: u64) {
        self.rollback_disk(end, segment_size);
        let mut state = self.state.lock().unwrap();
        state.rollback = false;
        state.appending = false;
        self.flushed.notify_all();
    }

    fn abort_append(&self, mut state: std::sync::MutexGuard<'_, FileState>, segment_size: u64) {
        let end = state.end;
        let prefix = state.prefix;
        if let Some(tail) = &mut state.tail {
            let committed = end.saturating_sub(tail.start) as usize;
            Arc::get_mut(&mut tail.data)
                .unwrap()
                .bytes
                .truncate(committed);
            if committed == 0 || prefix >= tail.end() {
                state.tail = None;
            }
        }
        state.rollback = true;
        let pending = state.flush_pending();
        drop(state);
        if !pending {
            self.complete_rollback(end, segment_size);
        }
    }

    fn rollback_disk(&self, start: u64, segment_size: u64) {
        let (abandoned, tail) = {
            let mut state = self.state.lock().unwrap();
            let abandoned = state.segments.split_off(&start.div_ceil(segment_size));
            let tail = state.segments.get(&(start / segment_size)).cloned();
            (abandoned, tail)
        };
        drop(abandoned);
        if let Some(tail) = tail {
            tail.rollback_to(start % segment_size);
        }
    }

    fn mark_closed(&self) {
        let _state = self.state.lock().unwrap();
        self.closed.store(true, Ordering::Release);
        self.flushed.notify_all();
    }

    fn wait_for_flush<'a>(
        &self,
        state: std::sync::MutexGuard<'a, FileState>,
        deadline: Instant,
    ) -> std::sync::MutexGuard<'a, FileState> {
        let remaining = deadline.saturating_duration_since(Instant::now());
        self.flushed
            .wait_timeout_while(state, remaining, |state| {
                state.flush_pending() && !self.closed.load(Ordering::Acquire)
            })
            .unwrap()
            .0
    }

    fn record_read(&self, len: usize) {
        let mut state = self.state.lock().unwrap();
        state.reads = state.reads.saturating_add(1);
        state.read_bytes = state.read_bytes.saturating_add(len as u64);
    }
}

struct ReadPlan {
    start: u64,
    data_start: u64,
    disk_end: u64,
    end: u64,
    segment_size: u64,
    segments: Vec<Arc<Segment>>,
}

impl ReadPlan {
    fn new(state: &FileState, start: u64, size: usize, segment_size: u64) -> Result<Self> {
        if size == 0 {
            return Err(Error::Invalid);
        }
        if start >= state.end {
            return Err(Error::End);
        }
        let end = start + (state.end - start).min(size as u64);
        let data_start = start.max(state.prefix).min(end);
        let disk_end = state.memory_start(end).clamp(data_start, end);
        let segments = if data_start < disk_end {
            let first = data_start / segment_size;
            let last = (disk_end - 1) / segment_size;
            let segments: Vec<_> = state
                .segments
                .range(first..=last)
                .map(|(_, segment)| segment.clone())
                .collect();
            if segments.len() as u64 != last - first + 1 {
                return Err(Error::Invalid);
            }
            segments
        } else {
            Vec::new()
        };
        Ok(Self {
            start,
            data_start,
            disk_end,
            end,
            segment_size,
            segments,
        })
    }

    fn len(&self) -> usize {
        (self.end - self.start) as usize
    }

    fn copy_tail(&self, state: &FileState, dst: &mut [u8]) {
        for tail in [state.oldest_tail(), state.tail.as_ref()]
            .into_iter()
            .flatten()
        {
            let start = self.disk_end.max(tail.start);
            let end = self.end.min(tail.end());
            if start < end {
                let offset = (start - tail.start) as usize;
                let size = (end - start) as usize;
                let first = (start - self.start) as usize;
                dst[first..first + size].copy_from_slice(&tail.data.bytes[offset..offset + size]);
            }
        }
    }

    fn read_into(&self, dst: &mut [u8], check: impl Fn() -> Result<()>) -> Result<()> {
        // Reads of the discarded prefix retain their original zero-fill semantics.
        dst[..(self.data_start - self.start) as usize].fill(0);
        let mut pos = self.data_start;
        for segment in &self.segments {
            check()?;
            let offset = pos % self.segment_size;
            let size = (self.disk_end - pos).min(self.segment_size - offset);
            let first = (pos - self.start) as usize;
            segment.with_file(false, |source| {
                file_io::read_exact_at(source, &mut dst[first..first + size as usize], offset)
            })?;
            pos += size;
        }
        check()
    }
}

fn write_tail(file: &SpillFile, start: u64, bytes: &[u8], segment_size: u64) -> Result<()> {
    let end = start + bytes.len() as u64;
    let mut pos = start;
    while pos < end {
        let (segment, offset) = {
            let state = file.state.lock().unwrap();
            pos = pos.max(state.prefix);
            if pos >= end || file.closed.load(Ordering::Acquire) {
                break;
            }
            let index = pos / segment_size;
            let segment = state
                .segments
                .get(&index)
                .expect("the append reserves each segment")
                .clone();
            (segment, pos - index * segment_size)
        };
        let size = (end - pos).min(segment_size - offset);
        let directory = &segment.directory;
        if directory.min_free_space > 0 {
            let space = file_io::space(&directory.path)?;
            if space.available < directory.min_free_space.saturating_add(size) {
                return Err(Error::DiskFull);
            }
        }
        let first = (pos - start) as usize;
        segment.with_file(true, |target| {
            if cfg!(target_os = "linux") && size >= 128 * 1024 {
                match file_io::allocate(target, offset..offset + size, file_io::Allocation::Reserve)
                {
                    Ok(()) => (),
                    Err(error) if error.kind() == io::ErrorKind::Unsupported => (),
                    Err(error) => return Err(error),
                }
            }
            file_io::write_all_at(target, &bytes[first..first + size as usize], offset)
        })?;
        pos += size;
    }
    Ok(())
}

struct WriteBufferBudget {
    capacity: usize,
    quota: Arc<Quota>,
}

pub struct Engine {
    directory: Arc<Directory>,
    segment_size: u64,
    buffer: Arc<Quota>,
    write_buffer: WriteBufferBudget,
    read_cache: Arc<Quota>,
    requests: Arc<Quota>,
    files: Mutex<HashMap<FileId, Arc<SpillFile>>>,
    next_group: AtomicU64,
    runtime: RwLock<Option<Runtime>>,
    stopping: AtomicBool,
}

#[derive(Debug, Eq, PartialEq)]
pub struct FileSnapshot {
    pub len: u64,
    pub prefix: u64,
    pub sealed: bool,
    pub group: i64,
    pub writes: u64,
    pub reads: u64,
    pub read_bytes: u64,
}

#[derive(Debug)]
pub struct Usage {
    pub disk_bytes: u64,
    pub buffer_bytes: u64,
    pub write_buffer_bytes: u64,
    pub cache_bytes: u64,
    pub disk_limit: u64,
}

impl Engine {
    pub fn new(root: &Path, options: Options) -> Result<Self> {
        if options.segment_size == 0 || options.max_requests == 0 || options.workers == 0 {
            return Err(Error::Invalid);
        }
        fs::create_dir_all(root)?;
        let root = fs::canonicalize(root)?;
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(root.join("lock"))?;
        let lock = file_io::ExclusiveFile::try_new(lock).map_err(|error| {
            if error.kind() == io::ErrorKind::WouldBlock {
                Error::Busy
            } else {
                Error::Io(error)
            }
        })?;
        let path = root.join("segments");
        match fs::remove_dir_all(&path) {
            Ok(()) => (),
            Err(error) if error.kind() == io::ErrorKind::NotFound => (),
            Err(error) => return Err(error.into()),
        }
        create_segment_directory(&path)?;
        let directory = Arc::new(Directory {
            path,
            _lock: lock,
            disk: Quota::new(options.disk_limit),
            retained_files: Quota::new(MAX_RETAINED_SEGMENT_FILES),
            min_free_space: options.min_free_space,
        });
        let runtime = Builder::new_current_thread()
            .thread_name("tmp-file-io")
            .max_blocking_threads(options.workers)
            .build()?;
        Ok(Self {
            directory,
            segment_size: options.segment_size,
            buffer: Arc::new(Quota::new(options.buffer_limit)),
            write_buffer: WriteBufferBudget {
                capacity: WRITE_BUFFER_SIZE,
                quota: Arc::new(Quota::notifying(WRITE_BUFFER_LIMIT)),
            },
            read_cache: Arc::new(Quota::new(cache_limit(options.buffer_limit))),
            requests: Arc::new(Quota::new(options.max_requests)),
            files: Mutex::new(HashMap::new()),
            next_group: AtomicU64::new(1),
            runtime: RwLock::new(Some(runtime)),
            stopping: AtomicBool::new(false),
        })
    }

    #[cfg(test)]
    fn with_tail_budget(mut self, capacity: usize, budget: u64) -> Self {
        self.write_buffer = WriteBufferBudget {
            capacity,
            quota: Arc::new(Quota::notifying(budget)),
        };
        self
    }

    pub fn new_group(&self) -> Result<i64> {
        let _runtime = self.active()?;
        next_id(&self.next_group).map(|id| id as i64)
    }

    pub fn open(&self, group: i64) -> Result<FileId> {
        let _runtime = self.active()?;
        let id = FileId(next_id(&NEXT_FILE_ID)?);
        self.files.lock().unwrap().insert(
            id,
            Arc::new(SpillFile {
                id,
                group,
                state: Mutex::default(),
                flushed: Condvar::new(),
                closed: AtomicBool::new(false),
            }),
        );
        Ok(id)
    }

    pub fn close(&self, id: FileId) -> Result<()> {
        if let Some(file) = self.files.lock().unwrap().remove(&id) {
            file.mark_closed();
            self.write_buffer.quota.notify();
        }
        Ok(())
    }

    fn file(&self, id: FileId) -> Result<Arc<SpillFile>> {
        self.files
            .lock()
            .unwrap()
            .get(&id)
            .cloned()
            .ok_or(Error::Closed)
    }

    pub fn files(&self) -> Vec<FileId> {
        self.files.lock().unwrap().keys().copied().collect()
    }

    pub fn snapshot(&self, id: FileId) -> Result<FileSnapshot> {
        let file = self.file(id)?;
        let state = file.state.lock().unwrap();
        Ok(FileSnapshot {
            len: state.end,
            prefix: state.prefix,
            sealed: state.sealed,
            group: file.group,
            writes: state.writes,
            reads: state.reads,
            read_bytes: state.read_bytes,
        })
    }

    pub fn usage(&self) -> Usage {
        Usage {
            disk_bytes: self.directory.disk.used(),
            buffer_bytes: self.buffer.used(),
            write_buffer_bytes: self.write_buffer.quota.used(),
            cache_bytes: self.read_cache.used(),
            disk_limit: self.directory.disk.limit.load(Ordering::Acquire),
        }
    }

    pub fn configure(&self, disk_limit: u64, buffer_limit: u64) {
        self.directory
            .disk
            .limit
            .store(disk_limit, Ordering::Release);
        self.buffer.limit.store(buffer_limit, Ordering::Release);
        let cache_limit = cache_limit(buffer_limit);
        self.read_cache.limit.store(cache_limit, Ordering::Release);
        if self.read_cache.used() > cache_limit {
            for file in self.files.lock().unwrap().values() {
                file.state.lock().unwrap().read_cache.clear();
            }
        }
    }

    pub fn seal(&self, id: FileId, deadline: Instant) -> Result<()> {
        let runtime = self.active()?;
        let runtime = runtime.as_ref().unwrap();
        let file = self.file(id)?;
        let mut state = file.state.lock().unwrap();
        if state.appending {
            return Err(Error::Busy);
        }
        state.sealed = true;
        loop {
            if file.closed.load(Ordering::Acquire) {
                return Err(Error::Closed);
            }
            state.flush_status()?;
            if !state.flush_pending() && state.tail.is_none() {
                break;
            }
            if Instant::now() >= deadline {
                return Err(Error::Timeout);
            }
            if !state.flush_pending() {
                self.flush_tail(runtime, &file, &mut state);
            }
            state = file.wait_for_flush(state, deadline);
        }
        if state.prefix == state.end {
            let removed = std::mem::take(&mut state.segments);
            drop(state);
            drop(removed);
        }
        Ok(())
    }

    pub fn reclaim_prefix(&self, id: FileId, offset: u64) -> Result<()> {
        let file = self.file(id)?;
        let mut state = file.state.lock().unwrap();
        if offset > state.end {
            return Err(Error::Invalid);
        }
        state.prefix = state.prefix.max(offset);
        let prefix = state.prefix;
        state.cursor = state.cursor.max(prefix);
        state.read_cache.retain(|entry| entry.offset >= prefix);
        if prefix == state.end && !state.appending {
            state.tail = None;
        }
        if let Some(Flush::Failed(tail, _)) = &mut state.flush {
            if tail.as_ref().is_some_and(|tail| tail.end() <= prefix) {
                *tail = None;
            }
        }
        let keep = state.prefix / self.segment_size;
        let remaining = if state.sealed && state.prefix == state.end {
            BTreeMap::new()
        } else {
            state.segments.split_off(&keep)
        };
        let removed = std::mem::replace(&mut state.segments, remaining);
        drop(state);
        drop(removed);
        Ok(())
    }

    fn flush_tail(&self, runtime: &Runtime, file: &Arc<SpillFile>, state: &mut FileState) {
        let tail = state.tail.take().unwrap();
        let start = tail.start;
        let data = tail.data.clone();
        state.flush = Some(Flush::Pending(tail));
        let file = file.clone();
        let segment_size = self.segment_size;
        runtime.spawn_blocking(move || {
            let result = write_tail(&file, start, &data.bytes, segment_size);
            let quota = result.is_err().then(|| data._charge.quota.clone());
            drop(data);
            let mut state = file.state.lock().unwrap();
            let Some(Flush::Pending(old)) = state.flush.take() else {
                unreachable!("only the worker completes a pending flush");
            };
            if let Err(error) = result {
                let error = match error {
                    Error::DiskFull => FlushError::DiskFull,
                    Error::Io(error) => FlushError::Io(error),
                    _ => unreachable!("writeback reports storage errors"),
                };
                let visible = (old.start < state.end && old.end() > state.prefix).then_some(old);
                state.flush = Some(Flush::Failed(visible, error));
            } else {
                drop(old);
            }
            if let Some(quota) = quota {
                quota.notify();
            }
            if state.rollback {
                let end = state.end;
                drop(state);
                file.complete_rollback(end, segment_size);
            } else {
                file.flushed.notify_all();
            }
        });
    }

    fn flush_for_capacity(&self, runtime: &Runtime) {
        let files: Vec<_> = self.files.lock().unwrap().values().cloned().collect();
        for file in files {
            let mut state = file.state.lock().unwrap();
            if state.flush.is_none()
                && state.tail.is_some()
                && !state.rollback
                && !file.closed.load(Ordering::Acquire)
            {
                self.flush_tail(runtime, &file, &mut state);
                return;
            }
        }
    }

    pub fn append(&self, id: FileId, bytes: &[u8], deadline: Instant) -> Result<usize> {
        if bytes.is_empty() {
            return Err(Error::Invalid);
        }
        let runtime = self.active()?;
        let runtime = runtime.as_ref().unwrap();
        let _slot = self.request_slot(deadline)?;
        let file = self.file(id)?;
        let mut state = file.state.lock().unwrap();
        if file.closed.load(Ordering::Acquire) {
            return Err(Error::Closed);
        }
        state.flush_status()?;
        if state.sealed {
            return Err(Error::Sealed);
        }
        if state.appending {
            return Err(Error::Busy);
        }
        let end = state
            .end
            .checked_add(bytes.len() as u64)
            .filter(|&end| end <= i64::MAX as u64)
            .ok_or(Error::Invalid)?;
        file.reserve_append(&mut state, end, self.segment_size, &self.directory)?;
        state.appending = true;

        let mut consumed = 0;
        loop {
            let error = if file.closed.load(Ordering::Acquire) {
                Some(Error::Closed)
            } else if Instant::now() >= deadline {
                Some(Error::Timeout)
            } else {
                state.flush_status().err()
            };
            if let Some(error) = error {
                file.abort_append(state, self.segment_size);
                return Err(error);
            }
            if consumed == bytes.len() {
                state.end = end;
                state.writes = state.writes.saturating_add(1);
                state.appending = false;
                return Ok(consumed);
            }

            if state.tail.is_none() {
                let budget = &self.write_buffer;
                let generation = budget.quota.generation();
                match Buffer::try_new(&budget.quota, budget.capacity) {
                    Ok(Some(data)) => {
                        let start = state.end + consumed as u64;
                        state.tail = Some(Tail {
                            start,
                            data: Arc::new(data),
                        });
                    }
                    Ok(None) => {
                        drop(state);
                        self.flush_for_capacity(runtime);
                        budget.quota.wait_for(
                            generation,
                            budget.capacity as u64,
                            deadline,
                            &file.closed,
                        );
                        state = file.state.lock().unwrap();
                        continue;
                    }
                    Err(error) => {
                        file.abort_append(state, self.segment_size);
                        return Err(error);
                    }
                }
            }
            let tail = state.tail.as_mut().unwrap();
            let data = Arc::get_mut(&mut tail.data).unwrap();
            let available = self.write_buffer.capacity - data.bytes.len();
            if available == 0 {
                if state.flush_pending() {
                    state = file.wait_for_flush(state, deadline);
                } else {
                    self.flush_tail(runtime, &file, &mut state);
                }
                continue;
            }
            let size = available.min(bytes.len() - consumed);
            data.bytes
                .extend_from_slice(&bytes[consumed..consumed + size]);
            consumed += size;
        }
    }

    /// None reserves a range at the sequential cursor. Explicit offsets leave it unchanged.
    pub fn read(
        &self,
        id: FileId,
        offset: Option<u64>,
        len: usize,
        deadline: Instant,
    ) -> Result<Request<Buffer>> {
        let runtime = self.active()?;
        let slot = self.request_slot(deadline)?;
        let file = self.file(id)?;
        let mut state = file.state.lock().unwrap();
        if file.closed.load(Ordering::Acquire) {
            return Err(Error::Closed);
        }
        let plan = ReadPlan::new(
            &state,
            offset.unwrap_or(state.cursor),
            len,
            self.segment_size,
        )?;
        let mut buffer = Buffer::new(&self.buffer, plan.len())?;
        buffer.bytes.resize(plan.len(), 0);
        plan.copy_tail(&state, &mut buffer.bytes);
        if offset.is_none() {
            state.cursor = plan.end;
        }
        drop(state);
        if plan.segments.is_empty() && plan.disk_end < plan.end {
            let result = if Instant::now() >= deadline {
                Err(Error::Timeout)
            } else {
                file.record_read(plan.len());
                Ok(buffer)
            };
            return Ok(Request::completed(result, deadline));
        }
        Ok(Self::submit(
            runtime.as_ref().unwrap(),
            slot,
            deadline,
            move |completion, slot| {
                let len = plan.len();
                let result = plan
                    .read_into(&mut buffer.bytes, || completion.control.check())
                    .map(|()| buffer);
                drop(plan);
                drop(slot);
                completion.publish(result, |completed| {
                    if completed {
                        file.record_read(len);
                    }
                });
            },
        ))
    }

    /// Synchronous positioned read. The destination is borrowed only for this call.
    /// A blocking filesystem call can finish after the deadline, in which case the
    /// caller receives a timeout with the destination still in its possession.
    pub fn read_at(
        &self,
        id: FileId,
        offset: u64,
        dst: &mut [u8],
        deadline: Instant,
    ) -> Result<usize> {
        self.read_into(id, Some(offset), dst, deadline)
    }

    fn read_into(
        &self,
        id: FileId,
        offset: Option<u64>,
        dst: &mut [u8],
        deadline: Instant,
    ) -> Result<usize> {
        let _runtime = self.active()?;
        let _slot = self.request_slot(deadline)?;
        let file = self.file(id)?;
        let check_deadline = || {
            if Instant::now() >= deadline {
                Err(Error::Timeout)
            } else {
                Ok(())
            }
        };
        let mut state = file.state.lock().unwrap();
        if file.closed.load(Ordering::Acquire) {
            return Err(Error::Closed);
        }
        let start = offset.unwrap_or(state.cursor);
        let requested = (state.end.saturating_sub(start)).min(dst.len() as u64) as usize;
        let cacheable = offset.is_some()
            && start >= state.prefix
            && start + requested as u64 <= state.memory_start(state.end)
            && (MIN_CACHED_READ..=MAX_CACHED_READ).contains(&requested);
        if cacheable {
            if let Some(data) = state.lookup_read(start, requested) {
                drop(state);
                dst[..requested].copy_from_slice(data.as_ref().as_ref());
                check_deadline()?;
                file.record_read(requested);
                return Ok(requested);
            }
        }
        let plan = ReadPlan::new(&state, start, dst.len(), self.segment_size)?;
        plan.copy_tail(&state, dst);
        if offset.is_none() {
            state.cursor = plan.end;
        }
        drop(state);
        let len = plan.len();
        plan.read_into(&mut dst[..len], check_deadline)?;
        if cacheable {
            file.state
                .lock()
                .unwrap()
                .cache_read(start, &dst[..len], &self.read_cache);
        }
        file.record_read(len);
        Ok(len)
    }

    fn active(&self) -> Result<RwLockReadGuard<'_, Option<Runtime>>> {
        let runtime = self.runtime.read().unwrap();
        if runtime.is_some() && !self.stopping.load(Ordering::Acquire) {
            Ok(runtime)
        } else {
            Err(Error::Closed)
        }
    }

    /// Stops admission, joins accepted I/O, and removes this instance's segments.
    /// The directory lock remains held until the engine is dropped.
    pub fn shutdown(&self) -> Result<()> {
        self.stopping.store(true, Ordering::Release);
        for file in self.files.lock().unwrap().values() {
            file.mark_closed();
        }
        self.write_buffer.quota.notify();
        let mut runtime = self.runtime.write().unwrap();
        if let Some(runtime) = runtime.take() {
            if tokio::runtime::Handle::try_current().is_ok() {
                // Runtime drop blocks, so do it outside the calling Tokio context.
                let thread = std::thread::spawn(move || drop(runtime));
                let _ = thread.join();
            } else {
                drop(runtime);
            }
        }
        self.files.lock().unwrap().clear();
        match fs::remove_dir_all(&self.directory.path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    fn request_slot(&self, deadline: Instant) -> Result<Charge> {
        if Instant::now() >= deadline {
            return Err(Error::Timeout);
        }
        if !self.requests.reserve(1) {
            return Err(Error::Busy);
        }
        Ok(Charge {
            quota: self.requests.clone(),
            amount: 1,
        })
    }

    fn submit<T: Send + 'static>(
        runtime: &Runtime,
        slot: Charge,
        deadline: Instant,
        run: impl FnOnce(&Completion<T>, Charge) + Send + 'static,
    ) -> Request<T> {
        let state = Arc::new(Completion {
            control: Control {
                deadline,
                canceled: AtomicBool::new(false),
            },
            result: Mutex::new(None),
            ready: Condvar::new(),
        });
        let worker = state.clone();
        runtime.spawn_blocking(move || {
            run(&worker, slot);
        });
        Request(state)
    }
}

#[cfg(unix)]
fn create_segment_directory(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    fs::DirBuilder::new().mode(0o700).create(path)
}

#[cfg(not(unix))]
fn create_segment_directory(path: &Path) -> io::Result<()> {
    fs::create_dir(path)
}

fn next_id(counter: &AtomicU64) -> Result<u64> {
    counter
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| {
            id.checked_add(1).filter(|&next| next <= i64::MAX as u64)
        })
        .map_err(|_| Error::Invalid)
}

impl Drop for Engine {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}

pub struct Buffer {
    bytes: Vec<u8>,
    _charge: Charge,
}

impl Buffer {
    fn new(quota: &Arc<Quota>, len: usize) -> Result<Self> {
        Self::try_new(quota, len)?.ok_or(Error::BufferQuota)
    }

    fn try_new(quota: &Arc<Quota>, len: usize) -> Result<Option<Self>> {
        let amount = len as u64;
        if !quota.reserve(amount) {
            return Ok(None);
        }
        let charge = Charge {
            quota: quota.clone(),
            amount,
        };
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(len)
            .map_err(|_| Error::BufferQuota)?;
        Ok(Some(Self {
            bytes,
            _charge: charge,
        }))
    }
}

fn cache_limit(buffer_limit: u64) -> u64 {
    (buffer_limit / 8).min(8 * 1024 * 1024)
}

impl AsRef<[u8]> for Buffer {
    fn as_ref(&self) -> &[u8] {
        &self.bytes
    }
}

struct Control {
    deadline: Instant,
    canceled: AtomicBool,
}

impl Control {
    fn check(&self) -> Result<()> {
        if Instant::now() >= self.deadline {
            Err(Error::Timeout)
        } else if self.canceled.load(Ordering::Acquire) {
            Err(Error::Canceled)
        } else {
            Ok(())
        }
    }
}

struct Completion<T> {
    control: Control,
    result: Mutex<Option<Result<T>>>,
    ready: Condvar,
}

impl<T> Completion<T> {
    fn publish(&self, result: Result<T>, finish: impl FnOnce(bool)) {
        let mut ready = self.result.lock().unwrap();
        let result = self.control.check().and(result);
        finish(result.is_ok());
        *ready = Some(result);
        self.ready.notify_all();
    }
}

pub struct Request<T>(Arc<Completion<T>>);

impl<T> Request<T> {
    fn completed(result: Result<T>, deadline: Instant) -> Self {
        Self(Arc::new(Completion {
            control: Control {
                deadline,
                canceled: AtomicBool::new(false),
            },
            result: Mutex::new(Some(result)),
            ready: Condvar::new(),
        }))
    }

    pub fn cancel(&self) {
        let _result = self.0.result.lock().unwrap();
        self.0.control.canceled.store(true, Ordering::Release);
        self.0.ready.notify_all();
    }

    pub fn is_ready(&self) -> bool {
        self.0.result.lock().unwrap().is_some()
    }

    pub fn wait(self) -> Result<T> {
        let mut result = self.0.result.lock().unwrap();
        loop {
            if let Some(result) = result.take() {
                return result;
            }
            self.0.control.check()?;
            let remaining = self
                .0
                .control
                .deadline
                .saturating_duration_since(Instant::now());
            let (next, _) = self.0.ready.wait_timeout(result, remaining).unwrap();
            result = next;
        }
    }
}

impl<T> Drop for Request<T> {
    fn drop(&mut self) {
        self.cancel();
    }
}

#[cfg(feature = "cxx")]
pub mod bridge;

#[cfg(test)]
mod tests;
