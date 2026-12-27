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

use checksum::{crc64, crc64_with_seed};
use crate::format::{
    copied_bytes, decode_group_header,
    encode_entry, encode_group, encode_local_headers, encode_segment_header, group_entries,
    segment_path, validate_group, validate_segment_header, zeroed_bytes, Error, GroupHeader,
    LocalHeaders, Result, SegmentHeader, SegmentSize, ENTRY_HEADER_SIZE, GROUP_HEADER_SIZE,
    SEGMENT_HEADER_SIZE,
};
use crate::replay::Wake;
use file_io::AlignedBuffer;
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, Weak};
use std::time::Duration;

const MANIFEST_FILE: &str = "manifest";
const INITIAL_MANIFEST: &str = "manifest.initializing";
const STAGED_SEGMENT_FILE: &str = "segment.log.tmp";
const MANIFEST_SIZE: usize = 128;
const MANIFEST_FILE_SIZE: usize = MANIFEST_SIZE * 2;
const MANIFEST_MAGIC: &[u8; 8] = b"WALMAN01";
const DIO_ALIGNMENT: usize = 4096;
pub const MAX_APPEND_BATCH_REQUESTS: usize = 128;
pub const MAX_APPEND_BATCH_BYTES: usize = 2 * 1024 * 1024;

pub struct ImportedGroup<'a> {
    pub source_lsn: u64,
    pub source_scn: u64,
    pub zero_padding_before: u32,
    pub bytes: &'a [u8],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BaseInfo {
    pub curr_lsn: u64,
    pub prev_lsn: u64,
    pub prev_scn: u64,
    pub prev_log_id: i64,
    pub prev_accumulated_checksum: u64,
}

impl BaseInfo {
    pub const ORIGIN: Self = Self {
        curr_lsn: 0,
        prev_lsn: 0,
        prev_scn: 0,
        prev_log_id: 0,
        prev_accumulated_checksum: 0,
    };
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AppendResult {
    pub lsn: u64,
    pub scn: u64,
    pub end_lsn: u64,
    pub end_scn: u64,
}

/// A reserved append that can be waited on independently of the stream.
pub struct DurableAppend {
    reserved: AppendResult,
    completion: Arc<AppendCompletion>,
}

impl DurableAppend {
    /// The position is reserved at enqueue time and may not be durable yet.
    pub fn position(&self) -> AppendResult {
        self.reserved
    }

    pub fn wait(self) -> Result<AppendResult> {
        self.completion.wait_durable()
    }
}

/// A local append whose application must be acknowledged after durability.
pub struct TrackedAppend {
    durable: DurableAppend,
    inner: Arc<StreamInner>,
}

impl TrackedAppend {
    pub fn position(&self) -> AppendResult {
        self.durable.position()
    }

    pub fn wait(self) -> Result<DurableApply> {
        Ok(DurableApply {
            receipt: self.durable.wait()?,
            inner: self.inner,
        })
    }
}

/// Records queued together in WAL order and tracked in the application frontier.
pub struct TrackedAppendBatch {
    preceding: Vec<AppendResult>,
    last: AppendResult,
    inner: Arc<StreamInner>,
}

impl TrackedAppendBatch {
    pub fn position(&self) -> AppendResult {
        self.last
    }

    pub fn is_complete(&self) -> bool {
        self.inner.durable_end_lsn.load(Ordering::Acquire) >= self.last.end_lsn
    }

    /// A durable tail proves all earlier records in this batch are durable.
    pub fn wait(self) -> Result<(Vec<DurableApply>, DurableApply)> {
        if !self.is_complete() {
            let state = self.inner.state.lock().map_err(|_| Error::Io)?;
            let state = self.inner.changed.wait_while(state, |state| {
                state.end_lsn < self.last.end_lsn && state.check_open().is_ok()
            }).map_err(|_| Error::Io)?;
            if state.end_lsn < self.last.end_lsn {
                state.check_open()?;
                return Err(Error::Corrupt);
            }
        }
        let preceding = self.preceding.into_iter().map(|receipt| DurableApply {
            receipt,
            inner: Arc::clone(&self.inner),
        }).collect();
        let last = DurableApply { receipt: self.last, inner: self.inner };
        Ok((preceding, last))
    }
}

impl From<TrackedAppend> for TrackedAppendBatch {
    fn from(last: TrackedAppend) -> Self {
        Self { preceding: Vec::new(), last: last.position(), inner: last.inner }
    }
}

/// Dropping this receipt leaves the application watermark pinned.
#[must_use]
pub struct DurableApply {
    receipt: AppendResult,
    inner: Arc<StreamInner>,
}

impl DurableApply {
    pub fn position(&self) -> AppendResult {
        self.receipt
    }

    pub fn mark_applied(self) -> Result<()> {
        self.mark_applied_with(Vec::new())
    }

    /// Advance application after publishing a decision and its preceding records together.
    pub fn mark_applied_with(self, preceding: Vec<Self>) -> Result<()> {
        let mut state = self.inner.state.lock().map_err(|_| Error::Io)?;
        let mut limit = self.receipt.lsn;
        for receipt in preceding.iter().rev() {
            if !Arc::ptr_eq(&self.inner, &receipt.inner)
                || receipt.receipt.lsn >= limit
                || !state.pending_apply.contains_key(&receipt.receipt.lsn)
            {
                return Err(Error::Invalid);
            }
            limit = receipt.receipt.lsn;
        }
        if state.pending_apply.remove(&self.receipt.lsn).is_none() {
            return Err(Error::Invalid);
        }
        for receipt in preceding {
            state.pending_apply.remove(&receipt.receipt.lsn);
        }
        Ok(())
    }
}

/// Keeps WAL segments at and after a reader's required position.
#[must_use]
pub struct ReadRetention {
    lsn: u64,
    inner: Arc<StreamInner>,
}

impl Drop for ReadRetention {
    fn drop(&mut self) {
        if let Ok(mut state) = self.inner.state.lock() {
            let readers = state.read_retention.get_mut(&self.lsn).unwrap();
            *readers -= 1;
            if *readers == 0 {
                state.read_retention.remove(&self.lsn);
            }
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct ApplyProgress {
    pub end_scn: u64,
    pub has_pending: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct Progress {
    pub begin_scn: u64,
    pub base_lsn: u64,
    pub end_lsn: u64,
    pub end_scn: u64,
    pub ref_scn: u64,
    pub used_disk: u64,
    pub unrecyclable_disk: u64,
    pub integrity: bool,
}

/// Durable WAL range available for recovery, captured under the stream lock.
#[derive(Clone, Copy, Debug)]
pub struct RecoveryBounds {
    pub retained_lsn: u64,
    pub durable_end_lsn: u64,
    pub durable_end_scn: u64,
    pub integrity: bool,
}

/// An applied segment boundary captured before selecting a checkpoint.
pub struct CheckpointRecycleBoundary<'a> {
    stream: &'a Stream,
    lsn: u64,
}

impl CheckpointRecycleBoundary<'_> {
    /// A tablet can require an earlier redo than the selected transaction
    /// cutoff. Keep the entire segment containing that entry.
    pub fn advance_through(mut self, required_lsn: u64) -> Result<u64> {
        self.lsn = self.lsn.min(self.stream.inner.segment_size.block_start(required_lsn));
        self.advance()
    }

    /// Advance the original stream after the caller has selected its checkpoint.
    pub fn advance(self) -> Result<u64> {
        self.stream.set_base_lsn(self.lsn).map(|progress| progress.base_lsn)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Next {
    Entry,
    End,
    BlockedByReplayablePoint,
}

pub enum Read<T> {
    Record(T),
    End,
    Blocked,
}

pub struct LogEntry<'a> {
    pub lsn: u64,
    pub scn: u64,
    pub end_lsn: u64,
    pub payload: &'a [u8],
}

pub struct LogGroup<'a> {
    pub end_lsn: u64,
    pub group: ImportedGroup<'a>,
}

pub struct EntryCursor(Cursor);
pub struct GroupCursor(Cursor);

impl EntryCursor {
    pub fn read(&mut self, through_scn: u64) -> Result<Read<LogEntry<'_>>> {
        let cursor = &mut self.0;
        Ok(match cursor.next(through_scn)? {
            Next::Entry => Read::Record(LogEntry {
                lsn: cursor.lsn(),
                scn: cursor.scn(),
                end_lsn: cursor.end_lsn(),
                payload: cursor.payload(),
            }),
            Next::End => Read::End,
            Next::BlockedByReplayablePoint => Read::Blocked,
        })
    }
}

impl GroupCursor {
    pub fn read(&mut self) -> Result<Option<LogGroup<'_>>> {
        let cursor = &mut self.0;
        match cursor.next(u64::MAX)? {
            Next::Entry => Ok(Some(LogGroup {
                end_lsn: cursor.end_lsn(),
                group: ImportedGroup {
                    source_lsn: cursor.lsn(),
                    source_scn: cursor.scn(),
                    zero_padding_before: cursor.zero_padding_before(),
                    bytes: cursor.bytes(),
                },
            })),
            Next::End => Ok(None),
            Next::BlockedByReplayablePoint => Err(Error::Corrupt),
        }
    }
}

#[derive(Clone, Debug)]
struct RecordMeta {
    lsn: u64,
    len: u64,
    header: GroupHeader,
}

#[derive(Clone, Debug)]
struct SegmentMeta {
    length: u64,
    header: SegmentHeader,
}

impl SegmentMeta {
    fn base_info(&self) -> BaseInfo {
        BaseInfo {
            curr_lsn: self.header.start_lsn,
            prev_lsn: self.header.prev_lsn,
            prev_scn: self.header.prev_scn,
            prev_log_id: self.header.prev_log_id,
            prev_accumulated_checksum: self.header.prev_accumulated_checksum,
        }
    }
}

impl RecordMeta {
    fn end_lsn(&self) -> u64 {
        self.lsn + self.len
    }
}

enum AppendKind {
    Submit,
    Durable,
    Tracked,
}

struct PendingAppend {
    payload: Vec<u8>,
    ref_scn: u64,
    completion: Option<Arc<AppendCompletion>>,
    result: AppendResult,
    bytes_len: usize,
}

impl PendingAppend {
    fn complete_durable(self, result: Result<AppendResult>) {
        if let Some(completion) = self.completion {
            completion.complete_durable(result);
        }
    }
}

#[derive(Default)]
struct AppendCompletion {
    durable: Mutex<Option<Result<AppendResult>>>,
    durable_changed: Condvar,
}

impl AppendCompletion {
    fn complete_durable(&self, result: Result<AppendResult>) {
        if let Ok(mut slot) = self.durable.lock() {
            *slot = Some(result);
            self.durable_changed.notify_one();
        }
    }

    fn wait_durable(&self) -> Result<AppendResult> {
        let mut result = self.durable.lock().map_err(|_| Error::Io)?;
        loop {
            if let Some(result) = result.take() {
                return result;
            }
            result = self.durable_changed.wait(result).map_err(|_| Error::Io)?;
        }
    }
}

struct PlannedRecord {
    lsn: u64,
    // Padding belongs to the following append and cannot advance application on its own.
    append_end: Option<BaseInfo>,
    // Local records keep only their headers here. Padding and imported
    // groups already contain their complete framing in bytes.
    headers: Option<LocalHeaders>,
    bytes: Vec<u8>,
    new_segment: Option<SegmentHeader>,
}

impl PlannedRecord {
    fn pieces(&self) -> [&[u8]; 2] {
        [self.headers.as_ref().map_or(&[], |h| h.as_slice()), &self.bytes]
    }

    fn len(&self) -> usize {
        self.pieces().iter().map(|piece| piece.len()).sum()
    }
}

struct AppendFile {
    id: u64,
    path: PathBuf,
    file: File,
    tail: Vec<u8>,
}

#[derive(Debug)]
pub(crate) struct WriteFailure {
    pub code: Error,
    pub operation: &'static str,
    pub path: Option<PathBuf>,
    pub raw_os_error: Option<i32>,
}

impl WriteFailure {
    fn new(code: Error, operation: &'static str) -> Self {
        Self {
            code,
            operation,
            path: None,
            raw_os_error: None,
        }
    }

    fn from_io(error: std::io::Error, path: &Path, operation: &'static str) -> Self {
        Self {
            raw_os_error: error.raw_os_error(),
            code: error.into(),
            operation,
            path: Some(path.to_path_buf()),
        }
    }
}

struct AppendBatch {
    segment_size: SegmentSize,
    previous: BaseInfo,
    records: Vec<PlannedRecord>,
    segments: BTreeMap<u64, SegmentMeta>,
    last_record: Option<RecordMeta>,
    end_lsn: u64,
    end_scn: u64,
    next_log_id: i64,
    accumulated_checksum: u64,
}

#[derive(Clone, Debug)]
struct Manifest {
    segment_size: SegmentSize,
    base_lsn: u64,
    previous: BaseInfo,
    ref_scn: u64,
}

struct ManifestWriter {
    file: File,
    generation: u64,
}

enum PendingApply {
    Reserved,
    Durable { before: BaseInfo },
}

struct State {
    directory: PathBuf,
    manifest_writer: Option<ManifestWriter>,
    append_file: Option<AppendFile>,
    manifest: Manifest,
    segments: BTreeMap<u64, SegmentMeta>,
    last_record: Option<RecordMeta>,
    end_lsn: u64,
    end_scn: u64,
    reserved_end_lsn: u64,
    reserved_end_scn: u64,
    next_log_id: i64,
    accumulated_checksum: u64,
    integrity: bool,
    closed: bool,
    io_in_progress: bool,
    unflushed_appends: usize,
    pending_apply: BTreeMap<u64, PendingApply>,
    read_retention: BTreeMap<u64, usize>,
    failed: Option<Error>,
}

#[derive(Default)]
struct AppendQueue {
    pending_appends: Vec<PendingAppend>,
    pending_append_bytes: usize,
    worker_started: bool,
}

type FlushCallback = Arc<dyn Fn(u64, u64) + Send + Sync + 'static>;
type FailureCallback = Arc<dyn Fn(&WriteFailure) + Send + Sync + 'static>;

struct StreamInner {
    segment_size: SegmentSize,
    state: Mutex<State>,
    durable_end_lsn: AtomicU64,
    // Transitions take the append queue lock, so blocked producers cannot miss
    // a fence. Admission probes only need the published state.
    local_append_epoch: AtomicU64,
    appends_closed: AtomicBool,
    appends: Mutex<AppendQueue>,
    worker_closed: Mutex<bool>,
    flush_callback: OnceLock<FlushCallback>,
    replay_wake: Mutex<Weak<Wake>>,
    failure_callback: OnceLock<FailureCallback>,
    failure_reported: AtomicBool,
    changed: Condvar,
    append_changed: Condvar,
    worker_changed: Condvar,
    handle_count: AtomicUsize,
}

impl StreamInner {
    fn wake_replay(&self) {
        if let Some(wake) = self.replay_wake.lock().unwrap().upgrade() {
            wake.notify_wal();
        }
    }
}

pub struct Stream {
    inner: Arc<StreamInner>,
}

impl Clone for Stream {
    fn clone(&self) -> Self {
        self.inner.handle_count.fetch_add(1, Ordering::Relaxed);
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        if self.inner.handle_count.fetch_sub(1, Ordering::AcqRel) == 1 {
            let _ = self.close();
        }
    }
}

/// An entry and its containing group in one WAL stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EntryPosition {
    lsn: u64,
    group_lsn: u64,
}

pub struct Cursor {
    inner: Arc<StreamInner>,
    next_lsn: u64,
    group_mode: bool,
    bytes: Vec<u8>,
    payload_offset: usize,
    entry_offset: usize,
    group_lsn: u64,
    current_lsn: u64,
    current_end_lsn: u64,
    current_scn: u64,
    current_log_id: i64,
    current_committed_end_lsn: u64,
    current_accumulated_checksum: u64,
    current_padding: bool,
    zero_padding_before: u32,
    next_min_scn: u64,
    seek_required: bool,
}

impl Stream {

    fn from_state(state: State) -> Self {
        Self {
            inner: Arc::new(StreamInner {
                segment_size: state.manifest.segment_size,
                durable_end_lsn: AtomicU64::new(state.end_lsn),
                state: Mutex::new(state),
                local_append_epoch: AtomicU64::new(0),
                appends_closed: AtomicBool::new(false),
                appends: Mutex::new(AppendQueue::default()),
                worker_closed: Mutex::new(false),
                flush_callback: OnceLock::new(),
                replay_wake: Mutex::new(Weak::new()),
                failure_callback: OnceLock::new(),
                failure_reported: AtomicBool::new(false),
                changed: Condvar::new(),
                append_changed: Condvar::new(),
                worker_changed: Condvar::new(),
                handle_count: AtomicUsize::new(1),
            }),
        }
    }

    pub fn create(path: impl AsRef<Path>, base: BaseInfo, ref_scn: u64) -> Result<Self> {
        Self::create_with_segment_size(path, base, ref_scn, SegmentSize::Standard)
    }

    pub fn create_with_segment_size(
        path: impl AsRef<Path>,
        base: BaseInfo,
        ref_scn: u64,
        size: SegmentSize,
    ) -> Result<Self> {
        create_state(path.as_ref(), base, ref_scn, size).map(Self::from_state)
    }

    pub fn segment_size(&self) -> SegmentSize {
        self.inner.segment_size
    }

    pub fn max_log_body_size(&self) -> usize {
        self.inner.segment_size.max_log_body_size()
    }

    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        open_state(path.as_ref(), file_io::read_exact_at).map(Self::from_state)
    }

    /// Whether the WAL has no durable history and can accompany new tablet metadata.
    /// Inspect the directory and manifest without running WAL recovery.
    pub fn is_pristine_bootstrap(directory: &Path) -> Result<bool> {
        let entries = match fs::read_dir(directory) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(true),
            Err(error) => return Err(error.into()),
        };
        let mut has_manifest = false;
        for entry in entries {
            let entry = entry?;
            if entry.file_name() == INITIAL_MANIFEST && entry.file_type()?.is_file() {
                continue;
            }
            if entry.file_name() != MANIFEST_FILE {
                return Ok(false);
            }
            has_manifest = true;
        }
        if !has_manifest {
            return Ok(true);
        }
        let file = File::open(directory.join(MANIFEST_FILE))?;
        let (_, manifest) = ManifestWriter::read(&file)?;
        Ok(manifest.base_lsn == 0 && manifest.previous == BaseInfo::ORIGIN && manifest.ref_scn == 0)
    }

    /// The engine calls this only under its instance lock, with no
    /// published tablet state. Any other WAL entry requires normal recovery.
    pub fn discard_incomplete_creation(directory: &Path) -> Result<()> {
        let mut entries = fs::read_dir(directory)?;
        if let Some(single) = entries.next().transpose()? {
            if single.file_name() == INITIAL_MANIFEST
                && single.file_type()?.is_file()
                && entries.next().transpose()?.is_none()
            {
                fs::remove_file(single.path())?;
                sync_directory(directory)?;
            }
        }
        Ok(())
    }

    fn lock(&self) -> Result<MutexGuard<'_, State>> {
        self.inner.state.lock().map_err(|_| Error::Io)
    }

    fn lock_appends(&self) -> Result<MutexGuard<'_, AppendQueue>> {
        self.inner.appends.lock().map_err(|_| Error::Io)
    }

    fn lock_for_write(&self) -> Result<MutexGuard<'_, State>> {
        let mut state = self.lock()?;
        while state.io_in_progress || state.unflushed_appends != 0 {
            state = self.inner.changed.wait(state).map_err(|_| Error::Io)?;
        }
        state.check_writable()?;
        Ok(state)
    }

    pub fn status(&self) -> Result<bool> {
        let state = self.lock()?;
        state.check_open()?;
        Ok(state.integrity)
    }

    pub(crate) fn watch_replay(&self, wake: &Arc<Wake>) -> Result<()> {
        let mut subscriber = self.inner.replay_wake.lock().map_err(|_| Error::Io)?;
        if subscriber.strong_count() != 0 {
            return Err(Error::Duplicate);
        }
        *subscriber = Arc::downgrade(wake);
        Ok(())
    }

    pub(crate) fn unwatch_replay(&self, wake: &Arc<Wake>) {
        let mut subscriber = self.inner.replay_wake.lock().unwrap();
        if subscriber.as_ptr() == Arc::as_ptr(wake) {
            *subscriber = Weak::new();
        }
    }

    pub fn set_flush_callback<F>(&self, callback: F) -> Result<()>
    where
        F: Fn(u64, u64) + Send + Sync + 'static,
    {
        self.inner
            .flush_callback
            .set(Arc::new(callback))
            .map_err(|_| Error::Invalid)
    }

    /// Control admission for every local append handle sharing this stream.
    /// Requests already enqueued remain eligible for durability.
    pub fn set_local_append_enabled(&self, enabled: bool) -> Result<()> {
        let _queue = self.lock_appends()?;
        if self.inner.appends_closed.load(Ordering::Acquire) {
            return Err(Error::Closed);
        }
        if (self.inner.local_append_epoch.load(Ordering::Acquire) & 1 == 0) != enabled {
            self.inner.local_append_epoch.fetch_add(1, Ordering::Release);
            self.inner.append_changed.notify_all();
        }
        Ok(())
    }

    pub fn check_local_append_enabled(&self) -> Result<()> {
        if self.inner.appends.is_poisoned() {
            return Err(Error::Io);
        }
        if self.inner.appends_closed.load(Ordering::Acquire) {
            Err(Error::Closed)
        } else if self.inner.local_append_epoch.load(Ordering::Acquire) & 1 != 0 {
            Err(Error::LocalAppendDisabled)
        } else {
            Ok(())
        }
    }

    /// Wait for the local tail accepted before fencing to become durable.
    pub fn wait_fenced_local_append(&self, timeout: Duration) -> Result<()> {
        let queue = self.lock_appends()?;
        if self.inner.local_append_epoch.load(Ordering::Acquire) & 1 == 0 {
            return Err(Error::Invalid);
        }
        let state = self.lock()?;
        let end_lsn = state.reserved_end_lsn;
        drop(queue);
        let (state, _) = self
            .inner
            .changed
            .wait_timeout_while(state, timeout, |state| {
                state.end_lsn < end_lsn && state.check_open().is_ok()
            })
            .map_err(|_| Error::Io)?;
        state.check_open()?;
        if state.end_lsn < end_lsn {
            return Err(Error::Timeout);
        }
        Ok(())
    }

    pub fn append(&self, payload: &[u8], ref_scn: u64) -> Result<AppendResult> {
        self.submit_durable(payload, ref_scn)?.wait()
    }

    pub fn submit_durable(&self, payload: &[u8], ref_scn: u64) -> Result<DurableAppend> {
        let (reserved, completion) =
            self.enqueue_append(Cow::Borrowed(payload), ref_scn, AppendKind::Durable)?;
        let completion = completion.ok_or(Error::Io)?;
        Ok(DurableAppend {
            reserved,
            completion,
        })
    }

    pub fn submit(&self, payload: &[u8], ref_scn: u64) -> Result<AppendResult> {
        self.enqueue_append(Cow::Borrowed(payload), ref_scn, AppendKind::Submit)
            .map(|(result, _)| result)
    }

    /// Reserve an append and pin the apply watermark until the durable receipt is applied.
    pub fn submit_for_apply(&self, payload: &[u8], ref_scn: u64) -> Result<TrackedAppend> {
        self.submit_tracked(Cow::Borrowed(payload), ref_scn)
    }

    /// Transfer an encoded record into the queue and track its application.
    pub fn submit_owned_for_apply(&self, payload: Vec<u8>, ref_scn: u64) -> Result<TrackedAppend> {
        self.submit_tracked(Cow::Owned(payload), ref_scn)
    }

    /// Reserve all records under one admission guard, in their supplied order.
    /// The worker can batch their writes and each record keeps its own apply receipt.
    pub fn submit_owned_batch_for_apply(&self, records: Vec<Vec<u8>>) -> Result<TrackedAppendBatch> {
        if records.is_empty() || records.len() > MAX_APPEND_BATCH_REQUESTS {
            return Err(Error::Invalid);
        }
        let bytes = records.iter().try_fold(0usize, |total, record| {
            if record.is_empty() || record.len() > self.max_log_body_size() {
                return Err(Error::Invalid);
            }
            total.checked_add(record.len()).ok_or(Error::Invalid)
        })?;
        if bytes > MAX_APPEND_BATCH_BYTES {
            return Err(Error::Invalid);
        }
        let mut queue = self.lock_append_admission(records.len(), bytes)?;
        let mut state = self.lock()?;
        state.check_writable()?;
        self.ensure_worker(&mut queue)?;
        let mut end_lsn = state.reserved_end_lsn;
        let mut end_scn = state.reserved_end_scn;
        let mut positions = Vec::with_capacity(records.len());
        for record in &records {
            let reserved = State::next_reservation(self.inner.segment_size, end_lsn, end_scn, record.len(), 0)?;
            end_lsn = reserved.end_lsn;
            end_scn = reserved.end_scn;
            positions.push(reserved);
        }
        // Publish only after every reservation succeeds.
        for pos in &positions {
            state.pending_apply.insert(pos.lsn, PendingApply::Reserved);
        }
        state.reserved_end_lsn = end_lsn;
        state.reserved_end_scn = end_scn;
        state.unflushed_appends += positions.len();
        drop(state);
        let last = positions.pop().expect("the append batch has at least one record");
        for (payload, result) in records.into_iter().zip(positions.iter().copied().chain([last])) {
            queue.enqueue_append(PendingAppend {
                bytes_len: payload.len(),
                payload,
                ref_scn: 0,
                completion: None,
                result,
            });
        }
        drop(queue);
        self.inner.append_changed.notify_one();
        Ok(TrackedAppendBatch {
            preceding: positions,
            last,
            inner: Arc::clone(&self.inner),
        })
    }

    /// Reserve ordered groups in one admission while preserving each group's
    /// durability position and per-record application receipts.
    pub fn submit_grouped_for_apply(
        &self,
        groups: Vec<Vec<Vec<u8>>>,
    ) -> Result<Vec<TrackedAppendBatch>> {
        if groups.iter().any(Vec::is_empty) {
            return Err(Error::Invalid);
        }
        let lengths: Vec<_> = groups.iter().map(Vec::len).collect();
        let batch = self.submit_owned_batch_for_apply(groups.into_iter().flatten().collect())?;
        let mut positions = batch.preceding.into_iter().chain([batch.last]);
        Ok(lengths.into_iter().map(|length| {
            let preceding = positions.by_ref().take(length - 1).collect();
            let last = positions.next().expect("each group has a final position");
            TrackedAppendBatch { preceding, last, inner: Arc::clone(&batch.inner) }
        }).collect())
    }

    fn submit_tracked(&self, payload: Cow<'_, [u8]>, ref_scn: u64) -> Result<TrackedAppend> {
        let (reserved, completion) = self.enqueue_append(payload, ref_scn, AppendKind::Tracked)?;
        Ok(TrackedAppend {
            durable: DurableAppend {
                reserved,
                completion: completion.ok_or(Error::Io)?,
            },
            inner: Arc::clone(&self.inner),
        })
    }

    pub fn apply_progress(&self) -> Result<ApplyProgress> {
        let state = self.lock()?;
        state.check_open()?;
        Ok(ApplyProgress {
            end_scn: state.applied_boundary().prev_scn,
            has_pending: !state.pending_apply.is_empty(),
        })
    }

    /// The exact durable prefix preceding the first outstanding local application.
    /// As with applied_tail, callers coordinate untracked producers and retention.
    pub fn applied_boundary(&self) -> Result<BaseInfo> {
        let state = self.lock()?;
        state.check_open()?;
        if !state.integrity {
            return Err(Error::Corrupt);
        }
        Ok(state.applied_boundary())
    }

    /// Capture the durable tail once all tracked local appends are applied.
    /// The caller must coordinate untracked producers and retention separately.
    pub fn applied_tail(&self) -> Result<BaseInfo> {
        let state = self.lock()?;
        state.check_open()?;
        if !state.integrity {
            return Err(Error::Corrupt);
        }
        if !state.pending_apply.is_empty() {
            return Err(Error::ApplyPending);
        }
        Ok(state.durable_tail())
    }

    /// Return a segment boundary known to precede every pending application.
    /// Segment headers already carry the preceding record and checksum.
    pub fn applied_segment_boundary(&self) -> Result<BaseInfo> {
        let state = self.lock()?;
        state.check_open()?;
        if !state.integrity { return Err(Error::Corrupt); }
        let applied = state.applied_boundary();
        let limit = self.inner.segment_size.block_id(applied.curr_lsn);
        state.segments.range(..=limit).rev().map(|(_, segment)| segment.base_info())
            .find(|base| base.curr_lsn >= state.manifest.base_lsn && base.prev_scn <= applied.prev_scn)
            .or_else(|| (state.manifest.previous.prev_scn <= applied.prev_scn).then_some(state.manifest.previous))
            .ok_or(Error::ApplyPending)
    }

    pub fn checkpoint_recycle_boundary(&self) -> Result<CheckpointRecycleBoundary<'_>> {
        let lsn = self.applied_segment_boundary()?.curr_lsn;
        Ok(CheckpointRecycleBoundary { stream: self, lsn })
    }

    fn enqueue_append(
        &self,
        payload: Cow<'_, [u8]>,
        ref_scn: u64,
        kind: AppendKind,
    ) -> Result<(AppendResult, Option<Arc<AppendCompletion>>)> {
        if payload.is_empty() || payload.len() > self.max_log_body_size() || ref_scn == u64::MAX {
            return Err(Error::Invalid);
        }
        let payload = match payload {
            Cow::Borrowed(bytes) => copied_bytes(bytes)?,
            Cow::Owned(bytes) => bytes,
        };
        let bytes_len = payload.len();
        let completion = (!matches!(kind, AppendKind::Submit)).then(|| Arc::new(AppendCompletion::default()));
        let mut queue = self.lock_append_admission(1, bytes_len)?;
        let mut state = self.lock()?;
        state.check_writable()?;
        self.ensure_worker(&mut queue)?;
        let result = state.reserve_append(payload.len(), ref_scn)?;
        if matches!(kind, AppendKind::Tracked) {
            state.pending_apply.insert(result.lsn, PendingApply::Reserved);
        }
        state.unflushed_appends += 1;
        drop(state);
        queue.enqueue_append(PendingAppend {
            payload,
            ref_scn,
            completion: completion.clone(),
            result,
            bytes_len,
        });
        drop(queue);
        self.inner.append_changed.notify_one();
        Ok((result, completion))
    }

    fn lock_append_admission(&self, count: usize, bytes: usize) -> Result<MutexGuard<'_, AppendQueue>> {
        let mut queue = self.lock_appends()?;
        if self.inner.appends_closed.load(Ordering::Acquire) {
            return Err(Error::Closed);
        }
        let epoch = self.inner.local_append_epoch.load(Ordering::Acquire);
        if epoch & 1 != 0 {
            return Err(Error::LocalAppendDisabled);
        }
        while !self.inner.appends_closed.load(Ordering::Acquire)
            && self.inner.local_append_epoch.load(Ordering::Acquire) == epoch
            && !queue.can_queue_appends(count, bytes)
        {
            queue = self
                .inner
                .append_changed
                .wait(queue)
                .map_err(|_| Error::Io)?;
        }
        if self.inner.appends_closed.load(Ordering::Acquire) {
            return Err(Error::Closed);
        }
        if self.inner.local_append_epoch.load(Ordering::Acquire) != epoch {
            return Err(Error::LocalAppendDisabled);
        }
        Ok(queue)
    }

    fn ensure_worker(&self, queue: &mut AppendQueue) -> Result<()> {
        if !queue.worker_started {
            let inner = Arc::clone(&self.inner);
            std::thread::Builder::new()
                .name("wal-io".into())
                .spawn(move || Self::run_append_worker(inner))
                .map_err(|_| Error::Io)?;
            queue.worker_started = true;
        }
        Ok(())
    }

    fn run_append_worker(inner: Arc<StreamInner>) {
        let collect = std::env::var("SEEKDB_INSERT_WAL_COLLECT_US")
            .ok().and_then(|value| value.parse::<u64>().ok()).unwrap_or(0).min(2_000);
        let collect = Duration::from_micros(collect);
        let mut recently_busy = false;
        loop {
            match Self::take_next_append_batch(&inner, collect, recently_busy) {
                Ok(Some((requests, busy))) => {
                    recently_busy = busy;
                    Self::execute_append_batch(&inner, requests);
                }
                Ok(None) => break,
                Err(failure) => {
                    let state = inner.state.lock().ok();
                    State::fail_write(&inner, state, Vec::new(), failure);
                    break;
                }
            }
        }
        Self::finish_append_worker(&inner);
    }

    fn take_next_append_batch(
        inner: &StreamInner,
        collect: Duration,
        recently_busy: bool,
    ) -> std::result::Result<Option<(Vec<PendingAppend>, bool)>, WriteFailure> {
        let mut queue = inner
            .appends
            .lock()
            .map_err(|_| WriteFailure::new(Error::Io, "lock append queue"))?;
        let had_work = !queue.pending_appends.is_empty();
        while queue.pending_appends.is_empty() && !inner.appends_closed.load(Ordering::Acquire) {
            queue = inner
                .append_changed
                .wait(queue)
                .map_err(|_| WriteFailure::new(Error::Io, "wait for append queue"))?;
        }
        if queue.pending_appends.is_empty() {
            return Ok(None);
        }
        const WRITE_BATCH_EFFICIENCY_TARGET: usize = 32;
        if !collect.is_zero()
            && (had_work || recently_busy)
            && queue.pending_appends.len() < WRITE_BATCH_EFFICIENCY_TARGET
        {
            (queue, _) = inner.append_changed.wait_timeout_while(queue, collect, |queue| {
                !inner.appends_closed.load(Ordering::Acquire) && inner.local_append_epoch.load(Ordering::Acquire) & 1 == 0
                    && queue.pending_appends.len() < WRITE_BATCH_EFFICIENCY_TARGET
                    && queue.pending_append_bytes < MAX_APPEND_BATCH_BYTES
            }).map_err(|_| WriteFailure::new(Error::Io, "collect append requests"))?;
        }
        let requests = queue.take_append_batch();
        let busy = had_work || requests.len() > 1;
        inner.append_changed.notify_all();
        Ok(Some((requests, busy)))
    }

    fn finish_append_worker(inner: &StreamInner) {
        let drained = {
            let mut queue = inner
                .appends
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            inner.appends_closed.store(true, Ordering::Release);
            queue.pending_append_bytes = 0;
            std::mem::take(&mut queue.pending_appends)
        };
        if let Ok(mut state) = inner.state.lock() {
            state.unflushed_appends = state.unflushed_appends.saturating_sub(drained.len());
            state.closed = true;
        }
        inner.changed.notify_all();
        inner.wake_replay();
        for request in drained {
            request.complete_durable(Err(Error::Io));
        }
        if let Ok(mut closed) = inner.worker_closed.lock() {
            *closed = true;
            inner.worker_changed.notify_all();
        }
        inner.append_changed.notify_all();
    }

    fn execute_append_batch(
        inner: &Arc<StreamInner>,
        requests: Vec<PendingAppend>,
    ) {
        let mut state = match inner.state.lock() {
            Ok(state) => state,
            Err(poisoned) => {
                drop(poisoned);
                State::fail_write(
                    inner,
                    None,
                    requests,
                    WriteFailure::new(Error::Io, "lock WAL state for append"),
                );
                return;
            }
        };
        if let Err(error) = state.check_writable() {
            state.unflushed_appends = state.unflushed_appends.saturating_sub(requests.len());
            inner.changed.notify_all();
            drop(state);
            for request in requests {
                request.complete_durable(Err(error));
            }
            return;
        }
        State::execute_append_batch(state, inner, requests);
    }

    pub fn append_imported(&self, groups: &[ImportedGroup]) -> Result<AppendResult> {
        if groups.is_empty() {
            return Err(Error::Invalid);
        }
        let mut state = self.lock_for_write()?;
        let mut plan = AppendBatch::new(&state);
        for group in groups {
            plan.push_imported(group)?;
        }
        let last = groups.last().ok_or(Error::Invalid)?;
        if let Err(failure) = state.persist_append_batch(&mut plan) {
            let code = failure.code;
            State::fail_write(&self.inner, Some(state), Vec::new(), failure);
            return Err(code);
        }
        self.inner.durable_end_lsn.store(state.end_lsn, Ordering::Release);
        state.reserved_end_lsn = state.end_lsn;
        state.reserved_end_scn = state.end_scn;
        let result = AppendResult {
            lsn: last.source_lsn,
            scn: last.source_scn,
            end_lsn: state.end_lsn,
            end_scn: state.end_scn,
        };
        drop(state);
        self.inner.wake_replay();
        Ok(result)
    }

    pub fn recovery_bounds(&self) -> Result<RecoveryBounds> {
        let state = self.lock()?;
        state.check_open()?;
        Ok(RecoveryBounds {
            retained_lsn: state.manifest.base_lsn,
            durable_end_lsn: state.end_lsn,
            durable_end_scn: state.end_scn,
            integrity: state.integrity,
        })
    }

    pub fn progress(&self) -> Result<Progress> {
        let state = self.lock()?;
        state.check_open()?;
        let begin_scn = state
            .segments
            .range(self.inner.segment_size.block_id(state.manifest.base_lsn)..)
            .next()
            .map(|(_, segment)| segment.header.first_scn)
            .unwrap_or(state.manifest.previous.prev_scn);
        let unrecyclable_disk = state.end_lsn.saturating_sub(state.manifest.base_lsn);
        Ok(Progress {
            begin_scn,
            base_lsn: state.manifest.base_lsn,
            end_lsn: state.end_lsn,
            end_scn: state.end_scn,
            ref_scn: state.manifest.ref_scn,
            used_disk: state.segments.values().map(|segment| segment.length).sum(),
            unrecyclable_disk,
            integrity: state.integrity,
        })
    }

    pub fn base_info(&self, lsn: u64) -> Result<BaseInfo> {
        let state = self.lock_for_write()?;
        state.check_open()?;
        if lsn > state.end_lsn || lsn < state.manifest.base_lsn {
            return Err(Error::Invalid);
        }
        let previous = state.previous_info(lsn)?;
        Ok(BaseInfo {
            curr_lsn: lsn,
            ..previous
        })
    }

    /// Resolve a retained replay boundary without accepting offsets inside records or padding.
    pub fn replay_boundary(&self, lsn: u64) -> Result<Option<BaseInfo>> {
        let state = self.lock_for_write()?;
        state.check_open()?;
        if lsn < state.manifest.base_lsn || lsn > state.end_lsn {
            return Ok(None);
        }
        let previous = state.previous_info(lsn)?;
        Ok((previous.curr_lsn == lsn).then_some(previous))
    }

    /// The recovery log pins the retained range. Walk the requested boundaries
    /// in LSN order, keeping at most one segment open between lookups.
    pub(super) fn mismatched_boundary<T>(
        &self,
        positions: BTreeMap<(u64, u64), T>,
    ) -> Result<Option<T>> {
        let mut scanner = None;
        for ((lsn, scn), owner) in positions {
            let state = self.lock_for_write()?;
            state.check_open()?;
            let previous = state.previous_info_with_scanner(lsn, &mut scanner)?;
            if previous.curr_lsn != lsn || previous.prev_scn != scn {
                return Ok(Some(owner));
            }
        }
        Ok(None)
    }

    /// Retain the segment containing `lsn` and all later segments until the handle is dropped.
    pub fn retain_for_read(&self, lsn: u64) -> Result<ReadRetention> {
        self.retain_read_position(Some(lsn))
    }

    /// Atomically retain the current base and every later segment.
    pub fn retain_from_base(&self) -> Result<ReadRetention> {
        self.retain_read_position(None)
    }

    fn retain_read_position(&self, lsn: Option<u64>) -> Result<ReadRetention> {
        let mut state = self.lock()?;
        state.check_open()?;
        if !state.integrity {
            return Err(Error::Corrupt);
        }
        let lsn = lsn.unwrap_or(state.manifest.base_lsn);
        if lsn < state.manifest.base_lsn {
            return Err(Error::OutLower);
        }
        if lsn > state.end_lsn {
            return Err(Error::OutUpper);
        }
        *state.read_retention.entry(lsn).or_insert(0) += 1;
        Ok(ReadRetention {
            lsn,
            inner: Arc::clone(&self.inner),
        })
    }

    /// Advance toward an aligned base LSN, limited by the oldest retained read.
    /// The returned progress contains the base that was actually installed.
    pub fn set_base_lsn(&self, lsn: u64) -> Result<Progress> {
        let mut state = self.lock_for_write()?;
        if lsn > state.end_lsn || lsn < state.manifest.base_lsn || self.inner.segment_size.block_offset(lsn) != 0 {
            return Err(Error::Invalid);
        }
        let lsn = state
            .read_retention
            .first_key_value()
            .map_or(lsn, |(&reader_lsn, _)| lsn.min(self.inner.segment_size.block_start(reader_lsn)));
        if lsn > state.applied_boundary().curr_lsn {
            return Err(Error::ApplyPending);
        }
        let previous = state.previous_info(lsn)?;
        let mut manifest = state.manifest.clone();
        manifest.base_lsn = lsn;
        manifest.previous = BaseInfo {
            curr_lsn: lsn,
            ..previous
        };
        state.publish_manifest(&manifest)?;
        state.manifest = manifest;
        let minimum_block = self.inner.segment_size.block_id(lsn);
        if state
            .append_file
            .as_ref()
            .is_some_and(|file| file.id < minimum_block)
        {
            state.append_file = None;
        }
        let old_blocks: Vec<u64> = state
            .segments
            .range(..minimum_block)
            .map(|(id, _)| *id)
            .collect();
        for id in old_blocks {
            match fs::remove_file(segment_path(&state.directory, id)) {
                Ok(()) => {
                    state.segments.remove(&id);
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    state.segments.remove(&id);
                }
                Err(error) => return Err(error.into()),
            }
        }
        sync_directory(&state.directory)?;
        if lsn == state.end_lsn {
            state.last_record = None;
        }
        drop(state);
        self.inner.changed.notify_all();
        self.progress()
    }

    pub fn locate_by_scn(&self, scn: u64) -> Result<u64> {
        let state = self.lock()?;
        state.check_open()?;
        let (id, _) = state
            .segments
            .iter()
            .rfind(|(_, segment)| segment.header.first_scn <= scn)
            .ok_or(Error::OutLower)?;
        Ok((id * self.inner.segment_size.data_bytes()).max(state.manifest.base_lsn))
    }

    pub fn locate_by_lsn(&self, lsn: u64) -> Result<u64> {
        let state = self.lock()?;
        state.check_open()?;
        if state.last_record.is_none() {
            return Err(Error::OutLower);
        }
        let (record, _) = state.find_record(lsn)?;
        Ok(record.header.max_scn)
    }

    pub fn close(&self) -> Result<()> {
        let worker_started = {
            let queue = self.lock_appends()?;
            self.inner.appends_closed.store(true, Ordering::Release);
            queue.worker_started
        };
        self.inner.append_changed.notify_all();
        if !worker_started {
            let mut state = self.lock()?;
            state.closed = true;
            drop(state);
            self.inner.changed.notify_all();
            self.inner.wake_replay();
            let mut closed = self.inner.worker_closed.lock().map_err(|_| Error::Io)?;
            *closed = true;
            self.inner.worker_changed.notify_all();
            return Ok(());
        }
        let mut closed = self.inner.worker_closed.lock().map_err(|_| Error::Io)?;
        while !*closed {
            closed = self.inner.worker_changed.wait(closed).map_err(|_| Error::Io)?;
        }
        Ok(())
    }

    pub fn entries(&self, lsn: u64) -> EntryCursor {
        EntryCursor(self.cursor(lsn, false))
    }

    pub fn groups(&self, lsn: u64) -> GroupCursor {
        GroupCursor(self.cursor(lsn, true))
    }

    pub fn cursor(&self, lsn: u64, group_mode: bool) -> Cursor {
        Cursor::new(Arc::clone(&self.inner), lsn, group_mode)
    }
}

impl Cursor {
    pub fn max_log_body_size(&self) -> usize {
        self.inner.segment_size.max_log_body_size()
    }

    fn new(inner: Arc<StreamInner>, lsn: u64, group_mode: bool) -> Self {
        Self {
            inner,
            next_lsn: lsn,
            group_mode,
            bytes: Vec::new(),
            payload_offset: 0,
            entry_offset: 0,
            group_lsn: 0,
            current_lsn: 0,
            current_end_lsn: 0,
            current_scn: 0,
            current_log_id: 0,
            current_committed_end_lsn: 0,
            current_accumulated_checksum: 0,
            current_padding: false,
            zero_padding_before: 0,
            next_min_scn: 0,
            seek_required: true,
        }
    }

    fn lock(&self) -> Result<MutexGuard<'_, State>> {
        self.inner.state.lock().map_err(|_| Error::Io)
    }

    pub fn reuse(&mut self, lsn: u64) -> Result<()> {
        self.next_lsn = lsn;
        self.bytes.clear();
        self.entry_offset = 0;
        self.zero_padding_before = 0;
        self.seek_required = true;
        Ok(())
    }

    /// Capture the exact position of the entry most recently returned by this cursor.
    pub fn entry_position(&self) -> Option<EntryPosition> {
        (!self.group_mode && !self.bytes.is_empty()).then_some(EntryPosition {
            lsn: self.current_lsn,
            group_lsn: self.group_lsn,
        })
    }

    /// Load a known entry from this stream without scanning earlier groups.
    pub fn seek_entry(&mut self, position: EntryPosition) -> Result<()> {
        if self.group_mode {
            return Err(Error::Invalid);
        }
        let (meta, bytes) = {
            let state = self.lock()?;
            state.check_open()?;
            if position.group_lsn < state.manifest.base_lsn {
                return Err(Error::OutLower);
            }
            state.read_record(position.group_lsn)?
        };
        let (index, entry) = group_entries(&bytes[GROUP_HEADER_SIZE..], meta.lsn)?
            .into_iter()
            .enumerate()
            .find(|(_, entry)| entry.lsn == position.lsn && !entry.header.padding)
            .ok_or(Error::Partial)?;
        self.bytes = bytes;
        self.entry_offset = index;
        self.group_lsn = meta.lsn;
        self.next_lsn = meta.end_lsn();
        self.seek_required = false;
        self.zero_padding_before = 0;
        self.set_entry(&entry)
    }

    pub fn next(&mut self, replayable_point: u64) -> Result<Next> {
        self.zero_padding_before = 0;
        loop {
            if !self.group_mode && !self.bytes.is_empty() {
                let entries = group_entries(&self.bytes[GROUP_HEADER_SIZE..], self.group_lsn)?;
                let mut index = self.entry_offset + 1;
                while index < entries.len() {
                    let entry = &entries[index];
                    if entry.header.scn > replayable_point {
                        self.next_min_scn = entry.header.scn;
                        return Ok(Next::BlockedByReplayablePoint);
                    }
                    if !entry.header.padding {
                        self.entry_offset = index;
                        return self.set_entry(entry).map(|_| Next::Entry);
                    }
                    index += 1;
                }
            }
            let state = self.lock()?;
            state.check_open()?;
            if self.next_lsn < state.manifest.base_lsn {
                return Err(Error::OutLower);
            }
            if self.next_lsn >= state.end_lsn {
                return Ok(Next::End);
            }
            let remaining = self.inner.segment_size.remaining(self.next_lsn);
            let (read_lsn, zero_padding_before) = if remaining
                < (GROUP_HEADER_SIZE + ENTRY_HEADER_SIZE) as u64
                && self.next_lsn + remaining <= state.end_lsn
            {
                let next_lsn = state.skip_zero_padding(self.next_lsn)?;
                if !self.group_mode {
                    drop(state);
                    self.next_lsn = next_lsn;
                    self.bytes.clear();
                    continue;
                }
                if next_lsn == state.end_lsn {
                    return Ok(Next::End);
                }
                (next_lsn, remaining as u32)
            } else {
                (self.next_lsn, 0)
            };
            let (meta, bytes) = if self.seek_required {
                state.find_record(read_lsn)?
            } else {
                match state.read_record(read_lsn) {
                    Ok(record) => record,
                    Err(Error::OutUpper) => return Err(Error::Partial),
                    Err(error) => return Err(error),
                }
            };
            let header = validate_group(self.inner.segment_size, &bytes, meta.lsn)?;
            if self.group_mode {
                if read_lsn != meta.lsn {
                    return Err(Error::Partial);
                }
                drop(state);
                self.bytes = bytes;
                self.payload_offset = GROUP_HEADER_SIZE;
                self.group_lsn = meta.lsn;
                self.current_lsn = meta.lsn;
                self.current_end_lsn = meta.end_lsn();
                self.current_scn = header.max_scn;
                self.current_log_id = header.log_id;
                self.current_committed_end_lsn = header.committed_end_lsn;
                self.current_accumulated_checksum = header.accumulated_checksum;
                self.current_padding = header.padding;
                self.zero_padding_before = zero_padding_before;
                self.next_lsn = meta.end_lsn();
                self.next_min_scn = 0;
                self.seek_required = false;
                return Ok(Next::Entry);
            }
            let entries = group_entries(&bytes[GROUP_HEADER_SIZE..], meta.lsn)?;
            let mut index = entries
                .iter()
                .position(|entry| entry.lsn >= self.next_lsn)
                .ok_or(Error::Partial)?;
            if entries[index].lsn != self.next_lsn && self.next_lsn != meta.lsn {
                return Err(Error::Partial);
            }
            while index < entries.len() && entries[index].header.padding {
                index += 1;
            }
            if index == entries.len() {
                drop(state);
                self.bytes.clear();
                self.next_lsn = meta.end_lsn();
                continue;
            }
            if entries[index].header.scn > replayable_point {
                drop(state);
                self.next_min_scn = entries[index].header.scn;
                return Ok(Next::BlockedByReplayablePoint);
            }
            drop(state);
            self.bytes = bytes;
            self.entry_offset = index;
            self.group_lsn = meta.lsn;
            self.current_lsn = meta.lsn;
            self.current_end_lsn = meta.end_lsn();
            self.next_lsn = meta.end_lsn();
            self.seek_required = false;
            return self.set_entry(&entries[index]).map(|_| Next::Entry);
        }
    }

    fn set_entry(&mut self, entry: &crate::format::EntryMeta) -> Result<()> {
        self.payload_offset = GROUP_HEADER_SIZE + entry.offset + ENTRY_HEADER_SIZE;
        self.current_lsn = entry.lsn;
        self.current_end_lsn = entry.lsn + ENTRY_HEADER_SIZE as u64 + entry.header.data_len as u64;
        self.current_scn = entry.header.scn;
        self.current_log_id = 0;
        self.current_committed_end_lsn = 0;
        self.current_accumulated_checksum = entry.header.data_checksum;
        self.current_padding = entry.header.padding;
        self.next_min_scn = 0;
        Ok(())
    }

    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub fn payload(&self) -> &[u8] {
        let end = self.payload_offset.saturating_add(self.payload_len());
        if end <= self.bytes.len() {
            &self.bytes[self.payload_offset..end]
        } else {
            &[]
        }
    }

    pub fn payload_len(&self) -> usize {
        if self.group_mode {
            self.bytes.len().saturating_sub(GROUP_HEADER_SIZE)
        } else {
            self.current_end_lsn.saturating_sub(self.current_lsn) as usize - ENTRY_HEADER_SIZE
        }
    }

    pub fn lsn(&self) -> u64 {
        self.current_lsn
    }
    pub fn end_lsn(&self) -> u64 {
        self.current_end_lsn
    }
    pub fn next_lsn(&self) -> u64 {
        self.next_lsn
    }
    pub fn scn(&self) -> u64 {
        self.current_scn
    }
    pub fn log_id(&self) -> i64 {
        self.current_log_id
    }
    pub fn committed_end_lsn(&self) -> u64 {
        self.current_committed_end_lsn
    }
    pub fn accumulated_checksum(&self) -> u64 {
        self.current_accumulated_checksum
    }
    pub fn padding(&self) -> bool {
        self.current_padding
    }
    pub fn zero_padding_before(&self) -> u32 {
        self.zero_padding_before
    }
    pub fn next_min_scn(&self) -> u64 {
        self.next_min_scn
    }
}

impl AppendBatch {
    fn new(state: &State) -> Self {
        Self {
            records: Vec::new(),
            segment_size: state.manifest.segment_size,
            previous: state.manifest.previous,
            segments: state.segments
                .range(state.manifest.segment_size.block_id(state.end_lsn)..)
                .map(|(&id, segment)| (id, segment.clone()))
                .collect(),
            last_record: state.last_record.clone(),
            end_lsn: state.end_lsn,
            end_scn: state.end_scn,
            next_log_id: state.next_log_id,
            accumulated_checksum: state.accumulated_checksum,
        }
    }

    fn plan_appends(
        &mut self,
        requests: &mut [PendingAppend],
    ) -> std::result::Result<(), WriteFailure> {
        self.records.reserve(requests.len());
        for request in requests {
            let result = self
                .push(std::mem::take(&mut request.payload), request.ref_scn)
                .map_err(|error| WriteFailure::new(error, "plan append batch"))?;
            if result != request.result {
                return Err(WriteFailure::new(Error::Corrupt, "verify append reservation"));
            }
        }
        Ok(())
    }

    fn note_write(&mut self, lsn: u64, length: usize) -> Result<()> {
        let segment = self
            .segments
            .get_mut(&self.segment_size.block_id(lsn))
            .ok_or(Error::Invalid)?;
        segment.length = segment.length.max(self.segment_size.physical_offset(lsn) + length as u64);
        Ok(())
    }

    fn push_record(
        &mut self,
        lsn: u64,
        headers: Option<LocalHeaders>,
        bytes: Vec<u8>,
        meta: Option<RecordMeta>,
    ) -> Result<()> {
        let new_segment = if self.segments.contains_key(&self.segment_size.block_id(lsn)) {
            None
        } else {
            let meta = meta.as_ref().ok_or(Error::Invalid)?;
            let mut previous =
                self.last_record
                    .as_ref()
                    .map_or(self.previous, |record| BaseInfo {
                        curr_lsn: lsn,
                        prev_lsn: record.lsn,
                        prev_scn: record.header.max_scn,
                        prev_log_id: record.header.log_id,
                        prev_accumulated_checksum: record.header.accumulated_checksum,
                    });
            previous.curr_lsn = lsn;
            Some(SegmentHeader {
                start_lsn: lsn,
                prev_lsn: previous.prev_lsn,
                prev_scn: previous.prev_scn,
                prev_log_id: previous.prev_log_id,
                prev_accumulated_checksum: previous.prev_accumulated_checksum,
                first_scn: meta.header.max_scn,
            })
        };
        if let Some(header) = &new_segment {
            self.segments.insert(
                self.segment_size.block_id(lsn),
                SegmentMeta {
                    length: SEGMENT_HEADER_SIZE,
                    header: header.clone(),
                },
            );
        }

        let append_end = meta.as_ref().filter(|record| !record.header.padding)
            .map(|record| base_after_record(record.end_lsn(), record));
        if let Some(meta) = meta {
            self.last_record = Some(meta);
        }
        let record = PlannedRecord { lsn, append_end, headers, bytes, new_segment };
        self.note_write(lsn, record.len())?;
        self.records.push(record);
        Ok(())
    }

    fn push(&mut self, payload: Vec<u8>, ref_scn: u64) -> Result<AppendResult> {
        let scn = ref_scn.max(self.end_scn.saturating_add(1));
        let group_len = GROUP_HEADER_SIZE + ENTRY_HEADER_SIZE + payload.len();
        let mut lsn = self.end_lsn;
        let remaining = self.segment_size.remaining(lsn);
        if remaining < group_len as u64 {
            if remaining < (GROUP_HEADER_SIZE + ENTRY_HEADER_SIZE) as u64 {
                let bytes = zeroed_bytes(remaining as usize)?;
                self.push_record(lsn, None, bytes, None)?;
            } else {
                let payload_len = remaining as usize - GROUP_HEADER_SIZE - ENTRY_HEADER_SIZE;
                let entry = encode_entry(&zeroed_bytes(payload_len)?, scn, true)?;
                let group = encode_group(
                    &entry,
                    lsn,
                    scn,
                    self.next_log_id,
                    self.accumulated_checksum,
                    true,
                )?;
                let header = validate_group(self.segment_size, &group, lsn)?;
                self.push_record(
                    lsn,
                    None,
                    group,
                    Some(RecordMeta {
                        lsn,
                        len: remaining,
                        header: header.clone(),
                    }),
                )?;
                self.accumulated_checksum = header.accumulated_checksum;
                self.next_log_id = self.next_log_id.checked_add(1).ok_or(Error::Invalid)?;
            }
            self.end_lsn = lsn.checked_add(remaining).ok_or(Error::Invalid)?;
            lsn = self.end_lsn;
        }
        let (headers, header) = encode_local_headers(
            self.segment_size,
            &payload,
            lsn,
            scn,
            self.next_log_id,
            self.accumulated_checksum,
        )?;
        self.push_record(
            lsn,
            Some(headers),
            payload,
            Some(RecordMeta {
                lsn,
                len: group_len as u64,
                header: header.clone(),
            }),
        )?;
        self.end_lsn = lsn + group_len as u64;
        self.end_scn = scn;
        self.accumulated_checksum = header.accumulated_checksum;
        self.next_log_id = self.next_log_id.checked_add(1).ok_or(Error::Invalid)?;
        Ok(AppendResult {
            lsn: lsn + GROUP_HEADER_SIZE as u64,
            scn,
            end_lsn: self.end_lsn,
            end_scn: scn,
        })
    }

    fn push_imported(&mut self, group: &ImportedGroup) -> Result<()> {
        if group.source_lsn < self.end_lsn {
            return Err(Error::Duplicate);
        }
        let padding = u64::from(group.zero_padding_before);
        let gap = group.source_lsn - self.end_lsn;
        if gap != padding || group.source_scn == u64::MAX {
            return Err(Error::Invalid);
        }
        if padding != 0
            && (padding >= (GROUP_HEADER_SIZE + ENTRY_HEADER_SIZE) as u64
                || padding != self.segment_size.remaining(self.end_lsn))
        {
            return Err(Error::Invalid);
        }
        let header = validate_group(self.segment_size, group.bytes, group.source_lsn)?;
        if header.max_scn != group.source_scn
            || header.committed_end_lsn != group.source_lsn
            || header.log_id != self.next_log_id
            || header.accumulated_checksum
                != crc64_with_seed(
                    self.accumulated_checksum,
                    &header.data_checksum.to_le_bytes(),
                )
        {
            return Err(Error::Invalid);
        }
        if padding != 0 {
            self.push_record(self.end_lsn, None, zeroed_bytes(padding as usize)?, None)?;
        }
        self.push_record(
            group.source_lsn,
            None,
            copied_bytes(group.bytes)?,
            Some(RecordMeta {
                lsn: group.source_lsn,
                len: group.bytes.len() as u64,
                header: header.clone(),
            }),
        )?;
        self.end_lsn = group.source_lsn + group.bytes.len() as u64;
        self.end_scn = group.source_scn;
        self.next_log_id = self.next_log_id.checked_add(1).ok_or(Error::Invalid)?;
        self.accumulated_checksum = header.accumulated_checksum;
        Ok(())
    }
}

impl AppendQueue {
    fn can_queue_appends(&self, count: usize, payload_len: usize) -> bool {
        self.pending_appends.len() + count <= MAX_APPEND_BATCH_REQUESTS
            && (self.pending_appends.is_empty()
                || self.pending_append_bytes.saturating_add(payload_len) <= MAX_APPEND_BATCH_BYTES)
    }

    fn enqueue_append(&mut self, request: PendingAppend) {
        self.pending_append_bytes = self
            .pending_append_bytes
            .saturating_add(request.bytes_len);
        self.pending_appends.push(request);
    }

    fn take_append_batch(&mut self) -> Vec<PendingAppend> {
        let mut count = 0;
        let mut bytes = 0usize;
        for request in &self.pending_appends {
            if count == MAX_APPEND_BATCH_REQUESTS
                || (count > 0
                    && bytes.saturating_add(request.bytes_len) > MAX_APPEND_BATCH_BYTES)
            {
                break;
            }
            count += 1;
            bytes = bytes.saturating_add(request.bytes_len);
        }
        self.pending_append_bytes = self.pending_append_bytes.saturating_sub(bytes);
        self.pending_appends.drain(..count).collect()
    }

}

impl State {
    fn durable_tail(&self) -> BaseInfo {
        self.last_record.as_ref().map_or(self.manifest.previous, |record| {
            base_after_record(self.end_lsn, record)
        })
    }

    fn applied_boundary(&self) -> BaseInfo {
        match self.pending_apply.first_key_value() {
            Some((_, PendingApply::Durable { before })) => *before,
            // Reservations are ordered after all published durable records.
            Some((_, PendingApply::Reserved)) | None => self.durable_tail(),
        }
    }

    fn check_open(&self) -> Result<()> {
        if self.closed {
            Err(Error::Closed)
        } else if let Some(error) = self.failed {
            Err(error)
        } else {
            Ok(())
        }
    }

    fn publish_manifest(&mut self, manifest: &Manifest) -> Result<()> {
        self.manifest_writer
            .as_mut()
            .ok_or(Error::Io)?
            .write(manifest)
    }

    fn check_writable(&self) -> Result<()> {
        self.check_open()
    }

    fn reserve_append(&mut self, payload_len: usize, ref_scn: u64) -> Result<AppendResult> {
        let result = Self::next_reservation(
            self.manifest.segment_size, self.reserved_end_lsn, self.reserved_end_scn, payload_len, ref_scn,
        )?;
        self.reserved_end_lsn = result.end_lsn;
        self.reserved_end_scn = result.end_scn;
        Ok(result)
    }

    fn next_reservation(
        size: SegmentSize, end_lsn: u64, end_scn: u64, payload_len: usize, ref_scn: u64,
    ) -> Result<AppendResult> {
        let scn = ref_scn.max(end_scn.saturating_add(1));
        let group_len = GROUP_HEADER_SIZE
            .checked_add(ENTRY_HEADER_SIZE)
            .and_then(|len| len.checked_add(payload_len))
            .ok_or(Error::Invalid)? as u64;
        let mut lsn = end_lsn;
        let remaining = size.remaining(lsn);
        if remaining < group_len {
            lsn = lsn.checked_add(remaining).ok_or(Error::Invalid)?;
        }
        let end_lsn = lsn.checked_add(group_len).ok_or(Error::Invalid)?;
        Ok(AppendResult {
            lsn: lsn + GROUP_HEADER_SIZE as u64,
            scn,
            end_lsn,
            end_scn: scn,
        })
    }

    fn execute_append_batch(
        mut state: MutexGuard<'_, State>,
        inner: &Arc<StreamInner>,
        mut requests: Vec<PendingAppend>,
    ) {
        let mut plan = AppendBatch::new(&state);
        state.io_in_progress = true;
        let directory = state.directory.clone();
        let mut append_file = state.append_file.take();
        drop(state);
        let write_result = plan.plan_appends(&mut requests).and_then(|()| {
            Self::write_planned_records(plan.segment_size, &directory, &mut append_file, &plan.records)
        });
        let mut state = match inner.state.lock() {
            Ok(state) => state,
            Err(poisoned) => {
                drop(poisoned);
                let failure = write_result
                    .err()
                    .unwrap_or_else(|| WriteFailure::new(Error::Io, "lock WAL state after write"));
                Self::fail_write(inner, None, requests, failure);
                return;
            }
        };
        state.append_file = append_file;
        if let Err(failure) = write_result {
            Self::fail_write(inner, Some(state), requests, failure);
            return;
        }
        state.io_in_progress = false;
        state.unflushed_appends = state.unflushed_appends.saturating_sub(requests.len());
        // Publish the predecessor together with durability, before waking any
        // waiter. Each local append contributes one non-padding group.
        let mut before = state.durable_tail();
        for end in plan.records.iter().filter_map(|record| record.append_end) {
            let entry_lsn = end.prev_lsn + GROUP_HEADER_SIZE as u64;
            if let Some(pending) = state.pending_apply.get_mut(&entry_lsn) {
                *pending = PendingApply::Durable { before };
            }
            before = end;
        }
        state.publish_append_batch(&mut plan);
        inner.durable_end_lsn.store(state.end_lsn, Ordering::Release);
        inner.changed.notify_all();
        let flush_result = requests.last().map(|request| request.result);
        drop(state);
        for request in requests {
            let result = request.result;
            request.complete_durable(Ok(result));
        }
        if let Some(result) = flush_result {
            inner.wake_replay();
            Self::publish_flush(inner, result.end_lsn, result.end_scn);
        }
    }

    fn publish_flush(inner: &Arc<StreamInner>, end_lsn: u64, end_scn: u64) {
        if let Some(callback) = inner.flush_callback.get() {
            callback(end_lsn, end_scn);
        }
    }

    fn fail_write(
        inner: &StreamInner,
        mut state: Option<MutexGuard<'_, State>>,
        requests: Vec<PendingAppend>,
        failure: WriteFailure,
    ) {
        let mut code = failure.code;
        if let Some(state) = &mut state {
            code = *state.failed.get_or_insert(code);
            state.io_in_progress = false;
            state.unflushed_appends = state.unflushed_appends.saturating_sub(requests.len());
        }
        let callback = inner
            .failure_callback
            .get()
            .filter(|_| !inner.failure_reported.swap(true, Ordering::Relaxed));
        drop(state);
        inner.changed.notify_all();
        inner.wake_replay();
        if let Some(callback) = callback {
            callback(&failure);
        } else {
            tracing::error!(
                code = ?failure.code, operation = failure.operation,
                path = ?failure.path, os_error = ?failure.raw_os_error, "WAL write failed"
            );
        }
        for request in requests {
            request.complete_durable(Err(code));
        }
    }

    fn persist_append_batch(&mut self, plan: &mut AppendBatch) -> std::result::Result<(), WriteFailure> {
        Self::write_planned_records(plan.segment_size, &self.directory, &mut self.append_file, &plan.records)?;
        self.publish_append_batch(plan);
        Ok(())
    }

    fn publish_append_batch(&mut self, plan: &mut AppendBatch) {
        self.segments.extend(std::mem::take(&mut plan.segments));
        self.last_record = plan.last_record.take();
        self.end_lsn = plan.end_lsn;
        self.end_scn = plan.end_scn;
        self.next_log_id = plan.next_log_id;
        self.accumulated_checksum = plan.accumulated_checksum;
    }

    fn write_planned_records(
        size: SegmentSize,
        directory: &Path,
        append_file: &mut Option<AppendFile>,
        records: &[PlannedRecord],
    ) -> std::result::Result<(), WriteFailure> {
        let mut index = 0;
        while index < records.len() {
            let id = size.block_id(records[index].lsn);
            let create = records[index].new_segment.is_some();
            let start = if create {
                0
            } else {
                size.physical_offset(records[index].lsn)
            };
            let mut end = index;
            let mut write_len = if create {
                SEGMENT_HEADER_SIZE as usize
            } else {
                0
            };
            while end < records.len() && size.block_id(records[end].lsn) == id {
                write_len = write_len
                    .checked_add(records[end].len())
                    .ok_or_else(|| WriteFailure::new(Error::Invalid, "assemble segment write"))?;
                end += 1;
            }
            let header = records[index].new_segment.as_ref()
                .map(|header| encode_segment_header(id, header))
                .transpose()
                .map_err(|error| WriteFailure::new(error, "encode segment header"))?;
            let chunk = &records[index..end];
            let mut expected = if create { SEGMENT_HEADER_SIZE } else { start };
            for record in chunk {
                if size.physical_offset(record.lsn) != expected {
                    return Err(WriteFailure::new(Error::Invalid, "assemble segment write"));
                }
                expected = expected.checked_add(record.len() as u64)
                    .ok_or_else(|| WriteFailure::new(Error::Invalid, "assemble segment write"))?;
            }
            index = end;
            if create {
                *append_file = Some(open_append_file_with_failure(
                    size,
                    id,
                    directory.join(STAGED_SEGMENT_FILE),
                    true,
                    Vec::new(),
                )?);
            }
            let file = append_file
                .as_mut()
                .filter(|file| file.id == id)
                .ok_or_else(|| WriteFailure::new(Error::Io, "get append file"))?;
            let pieces = header.as_deref().into_iter()
                .chain(chunk.iter().flat_map(PlannedRecord::pieces));
            file.write(start, write_len, pieces)?;
            if create {
                file.publish(directory)?;
            } else {
                file_io::order_device_writes(&file.file).map_err(|error| {
                    WriteFailure::from_io(error, &file.path, "order segment writes")
                })?;
            }
        }
        Ok(())
    }

    fn read_record(&self, lsn: u64) -> Result<(RecordMeta, Vec<u8>)> {
        let id = self.manifest.segment_size.block_id(lsn);
        let segment = self.segments.get(&id).ok_or(Error::OutLower)?;
        let file = File::open(segment_path(&self.directory, id))?;
        read_record_from(
            self.manifest.segment_size,
            &file,
            segment.length,
            lsn,
            self.end_lsn.min(self.manifest.segment_size.block_end(id)),
        )
    }

    fn skip_zero_padding(&self, lsn: u64) -> Result<u64> {
        let id = self.manifest.segment_size.block_id(lsn);
        let segment = self.segments.get(&id).ok_or(Error::Corrupt)?;
        let remaining = self.manifest.segment_size.remaining(lsn);
        if self.manifest.segment_size.physical_offset(lsn) + remaining > segment.length {
            return Err(Error::Corrupt);
        }
        let file = File::open(segment_path(&self.directory, id))?;
        let mut padding = zeroed_bytes(remaining as usize)?;
        file_io::read_exact_at(&file, &mut padding, self.manifest.segment_size.physical_offset(lsn))?;
        if padding.iter().any(|byte| *byte != 0) {
            return Err(Error::Corrupt);
        }
        Ok(lsn + remaining)
    }

    fn find_record(&self, lsn: u64) -> Result<(RecordMeta, Vec<u8>)> {
        if lsn < self.manifest.base_lsn {
            return Err(Error::OutLower);
        }
        let id = self.manifest.segment_size.block_id(lsn);
        let Some(segment) = self.segments.get(&id) else {
            return Err(if self.last_record.is_none() {
                Error::OutLower
            } else {
                Error::OutUpper
            });
        };
        let mut scanner = SegmentScanner::new(
            self.manifest.segment_size,
            &self.directory,
            id,
            segment,
            self.end_lsn.min(self.manifest.segment_size.block_end(id)),
        )?;
        while let Some((record, bytes)) = scanner.next()? {
            if lsn < record.end_lsn() {
                return Ok((record, bytes));
            }
        }
        Err(Error::OutUpper)
    }

    fn previous_info(&self, lsn: u64) -> Result<BaseInfo> {
        self.previous_info_with_scanner(lsn, &mut None)
    }

    fn previous_info_with_scanner(
        &self,
        lsn: u64,
        scan: &mut Option<BoundaryScan>,
    ) -> Result<BaseInfo> {
        if lsn == self.manifest.base_lsn {
            return Ok(self.manifest.previous);
        }
        if lsn == self.end_lsn {
            if let Some(record) = &self.last_record {
                return Ok(base_after_record(lsn, record));
            }
        }
        let id = self.manifest.segment_size.block_id(lsn);
        let segment = self.segments.get(&id).ok_or(Error::Corrupt)?;
        let base = segment.base_info();
        if self.manifest.segment_size.block_offset(lsn) == 0 {
            return Ok(base);
        }
        let scan = match scan {
            Some(active) if active.previous.curr_lsn <= lsn && lsn < active.scanner.limit => active,
            _ => scan.insert(BoundaryScan {
                previous: base,
                scanner: SegmentScanner::new(
                    self.manifest.segment_size,
                    &self.directory,
                    id,
                    segment,
                    self.end_lsn.min(self.manifest.segment_size.block_end(id)),
                )?,
            }),
        };
        scan.previous_info(lsn)
    }
}

struct BoundaryScan {
    previous: BaseInfo,
    scanner: SegmentScanner,
}

impl BoundaryScan {
    fn previous_info(&mut self, lsn: u64) -> Result<BaseInfo> {
        // A lookup validates the first group at or past the requested LSN too.
        // Keep that lookahead for the next lookup without advancing past it.
        loop {
            if let Some(record) = &self.scanner.last_record {
                if record.lsn >= lsn {
                    break;
                }
                self.previous = base_after_record(record.end_lsn(), record);
            }
            if self.scanner.next()?.is_none() {
                break;
            }
        }
        Ok(self.previous)
    }
}

fn base_after_record(curr_lsn: u64, record: &RecordMeta) -> BaseInfo {
    BaseInfo {
        curr_lsn,
        prev_lsn: record.lsn,
        prev_scn: record.header.max_scn,
        prev_log_id: record.header.log_id,
        prev_accumulated_checksum: record.header.accumulated_checksum,
    }
}

fn read_record_from(
    size: SegmentSize,
    file: &File,
    segment_length: u64,
    lsn: u64,
    limit: u64,
) -> Result<(RecordMeta, Vec<u8>)> {
    if size.physical_offset(lsn) + GROUP_HEADER_SIZE as u64 > segment_length {
        return Err(Error::OutUpper);
    }
    let mut header_bytes = zeroed_bytes(GROUP_HEADER_SIZE)?;
    file_io::read_exact_at(file, &mut header_bytes, size.physical_offset(lsn))?;
    if header_bytes.iter().all(|byte| *byte == 0) {
        return Err(Error::OutUpper);
    }
    let header = decode_group_header(&header_bytes)?;
    let record_len = GROUP_HEADER_SIZE as u64 + header.data_len as u64;
    let record_end = lsn.checked_add(record_len).ok_or(Error::Corrupt)?;
    if record_len > size.remaining(lsn)
        || record_end > limit
        || size.physical_offset(lsn) + record_len > segment_length
    {
        return Err(Error::Corrupt);
    }
    let mut bytes = zeroed_bytes(record_len as usize)?;
    bytes[..GROUP_HEADER_SIZE].copy_from_slice(&header_bytes);
    file_io::read_exact_at(
        file,
        &mut bytes[GROUP_HEADER_SIZE..],
        size.physical_offset(lsn) + GROUP_HEADER_SIZE as u64,
    )?;
    let header = validate_group(size, &bytes, lsn)?;
    Ok((
        RecordMeta {
            lsn,
            len: record_len,
            header,
        },
        bytes,
    ))
}

struct SegmentScanner {
    segment_size: SegmentSize,
    file: File,
    segment_length: u64,
    limit: u64,
    lsn: u64,
    end_scn: u64,
    next_log_id: i64,
    accumulated_checksum: u64,
    last_record: Option<RecordMeta>,
}

impl SegmentScanner {
    fn new(size: SegmentSize, directory: &Path, id: u64, segment: &SegmentMeta, limit: u64) -> Result<Self> {
        let start = segment.header.start_lsn;
        if size.block_id(start) != id || limit < start || limit > size.block_end(id) {
            return Err(Error::Corrupt);
        }
        Ok(Self {
            segment_size: size,
            file: File::open(segment_path(directory, id))?,
            segment_length: segment.length,
            limit,
            lsn: start,
            end_scn: segment.header.prev_scn,
            next_log_id: segment
                .header
                .prev_log_id
                .checked_add(1)
                .ok_or(Error::Corrupt)?,
            accumulated_checksum: segment.header.prev_accumulated_checksum,
            last_record: None,
        })
    }

    fn follows_previous(&self, header: &GroupHeader) -> bool {
        header.committed_end_lsn == self.lsn
            && header.log_id == self.next_log_id
            && header.accumulated_checksum
                == crc64_with_seed(
                    self.accumulated_checksum,
                    &header.data_checksum.to_le_bytes(),
                )
    }

    fn next(&mut self) -> Result<Option<(RecordMeta, Vec<u8>)>> {
        loop {
            if self.lsn == self.limit {
                return Ok(None);
            }
            if self.lsn > self.limit {
                return Err(Error::Corrupt);
            }
            let remaining = self.segment_size.remaining(self.lsn);
            if remaining < (GROUP_HEADER_SIZE + ENTRY_HEADER_SIZE) as u64 {
                if self.lsn + remaining != self.limit
                    || self.segment_size.physical_offset(self.lsn) + remaining > self.segment_length
                {
                    return Err(Error::Corrupt);
                }
                let mut padding = zeroed_bytes(remaining as usize)?;
                file_io::read_exact_at(&self.file, &mut padding, self.segment_size.physical_offset(self.lsn))?;
                if padding.iter().any(|byte| *byte != 0) {
                    return Err(Error::Corrupt);
                }
                self.lsn += remaining;
                continue;
            }
            let (record, bytes) = read_record_from(self.segment_size, &self.file, self.segment_length, self.lsn, self.limit)?;
            let header = &record.header;
            if !self.follows_previous(header) {
                return Err(Error::Corrupt);
            }
            self.lsn = record.end_lsn();
            self.end_scn = header.max_scn;
            self.next_log_id = header.log_id.checked_add(1).ok_or(Error::Corrupt)?;
            self.accumulated_checksum = header.accumulated_checksum;
            self.last_record = Some(record.clone());
            return Ok(Some((record, bytes)));
        }
    }
}

fn tail_can_be_truncated(scanner: &SegmentScanner) -> Result<bool> {
    let file = &scanner.file;
    let mut offset = scanner.segment_size.physical_offset(scanner.lsn);
    // A complete group with a bad checksum is corruption, even if its
    // payload ends in zeros. Only the next group can run past physical EOF.
    if offset + GROUP_HEADER_SIZE as u64 <= scanner.segment_length {
        let mut bytes = [0; GROUP_HEADER_SIZE];
        file_io::read_exact_at(file, &mut bytes, offset)?;
        if let Ok(header) = decode_group_header(&bytes) {
            let len = GROUP_HEADER_SIZE as u64 + u64::from(header.data_len);
            return Ok(scanner.follows_previous(&header)
                && header.data_len >= ENTRY_HEADER_SIZE as u32
                && len <= scanner.segment_size.remaining(scanner.lsn)
                && offset + len > scanner.segment_length);
        }
    }
    let mut saw_zero = false;
    let mut bytes = [0; 16384];
    while offset < scanner.segment_length {
        let count = bytes.len().min((scanner.segment_length - offset) as usize);
        file_io::read_exact_at(file, &mut bytes[..count], offset)?;
        for byte in &bytes[..count] {
            if saw_zero && *byte != 0 {
                return Ok(false);
            }
            saw_zero |= *byte == 0;
        }
        offset += count as u64;
    }
    Ok(saw_zero)
}

fn create_state(directory: &Path, base: BaseInfo, ref_scn: u64, segment_size: SegmentSize) -> Result<State> {
    if base.curr_lsn < base.prev_lsn || ref_scn == u64::MAX {
        return Err(Error::Invalid);
    }
    if !directory.try_exists()? {
        return Err(Error::NotFound);
    }
    if !directory_is_empty(directory)? {
        return Err(Error::Duplicate);
    }
    let manifest = Manifest {
        segment_size,
        base_lsn: base.curr_lsn,
        previous: base,
        ref_scn,
    };
    let manifest_writer = ManifestWriter::create(directory, &manifest)?;
    sync_directory(directory)?;
    file_io::order_device_writes(&manifest_writer.file)?;
    Ok(State {
        directory: directory.to_path_buf(),
        manifest_writer: Some(manifest_writer),
        append_file: None,
        end_lsn: base.curr_lsn,
        end_scn: base.prev_scn,
        reserved_end_lsn: base.curr_lsn,
        reserved_end_scn: base.prev_scn,
        next_log_id: base.prev_log_id.checked_add(1).ok_or(Error::Invalid)?,
        accumulated_checksum: base.prev_accumulated_checksum,
        manifest,
        segments: BTreeMap::new(),
        last_record: None,
        integrity: true,
        closed: false,
        io_in_progress: false,
        unflushed_appends: 0,
        pending_apply: BTreeMap::new(),
        read_retention: BTreeMap::new(),
        failed: None,
    })
}

fn open_state(
    directory: &Path,
    read_segment_header: impl Fn(&File, &mut [u8], u64) -> std::io::Result<()>,
) -> Result<State> {
    let (manifest, manifest_writer) = ManifestWriter::open(directory)?;
    let size = manifest.segment_size;
    let mut ids = Vec::new();
    for item in fs::read_dir(directory)? {
        let item = item?;
        let name = item.file_name();
        let name = name.to_string_lossy();
        if let Some(hex) = name.strip_suffix(".log") {
            if hex.len() == 16 {
                if let Ok(id) = u64::from_str_radix(hex, 16) {
                    ids.push(id);
                }
            }
        }
    }
    ids.sort_unstable();
    let first_required = size.block_id(manifest.base_lsn);
    let (obsolete, retained) = ids.split_at(ids.partition_point(|id| *id < first_required));
    reclaim_obsolete_segments(directory, &manifest_writer.file, obsolete);
    let mut segments = BTreeMap::new();
    for id in retained.iter().copied() {
        if id != first_required + segments.len() as u64 {
            return Err(Error::Corrupt);
        }
        let path = segment_path(directory, id);
        let file = File::open(&path)?;
        let length = file.metadata()?.len();
        if !(SEGMENT_HEADER_SIZE..=size.physical_bytes()).contains(&length) {
            return Err(Error::Corrupt);
        }
        let mut segment_header = zeroed_bytes(SEGMENT_HEADER_SIZE as usize)?;
        read_segment_header(&file, &mut segment_header, 0)?;
        let header = validate_segment_header(&segment_header, id)?;
        if size.block_id(header.start_lsn) != id
            || header.start_lsn < manifest.base_lsn
            || header.first_scn < header.prev_scn
            || (id != first_required && size.block_offset(header.start_lsn) != 0)
        {
            return Err(Error::Corrupt);
        }
        segments.insert(id, SegmentMeta { length, header });
    }
    if let Some(segment) = segments.get(&first_required) {
        if segment.base_info() != manifest.previous {
            return Err(Error::Corrupt);
        }
    }
    let recovered = if let Some((&id, segment)) = segments.last_key_value() {
        let mut scanner = SegmentScanner::new(size, directory, id, segment, size.block_end(id))?;
        let mut first = true;
        loop {
            match scanner.next() {
                Ok(Some((record, _))) => {
                    if first && record.header.max_scn != segment.header.first_scn {
                        return Err(Error::Corrupt);
                    }
                    first = false;
                }
                Ok(None) | Err(Error::OutUpper) => break,
                Err(Error::Corrupt | Error::UnknownVersion) if tail_can_be_truncated(&scanner)? => {
                    break;
                }
                Err(error) => return Err(error),
            }
        }
        Some(scanner)
    } else {
        None
    };
    match fs::remove_file(directory.join(STAGED_SEGMENT_FILE)) {
        Ok(()) => sync_directory(directory)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
        Err(error) => return Err(error.into()),
    }
    let mut append_file = None;
    let (end_lsn, end_scn, next_log_id, accumulated_checksum, last_record) =
        if let Some(scanner) = recovered {
            let id = size.block_id(scanner.last_record.as_ref().ok_or(Error::Corrupt)?.lsn);
            let end_lsn = scanner.lsn;
            let valid_length = if size.block_id(end_lsn) == id {
                size.physical_offset(end_lsn)
            } else {
                size.physical_bytes()
            };
            let path = segment_path(directory, id);
            let tail = read_append_tail(&path, valid_length)?;
            let file = open_append_file(size, id, &path, false, tail)?;
            file.file.set_len(valid_length)?;
            reserve_segment(&file.file, valid_length, size)?;
            append_file = Some(file);
            if let Some(segment) = segments.get_mut(&id) {
                segment.length = valid_length;
            }
            (
                end_lsn,
                scanner.end_scn,
                scanner.next_log_id,
                scanner.accumulated_checksum,
                scanner.last_record,
            )
        } else {
            (
                manifest.base_lsn,
                manifest.previous.prev_scn,
                manifest.previous.prev_log_id.checked_add(1).ok_or(Error::Corrupt)?,
                manifest.previous.prev_accumulated_checksum,
                None,
            )
        };
    Ok(State {
        directory: directory.to_path_buf(),
        manifest_writer: Some(manifest_writer),
        append_file,
        manifest,
        segments,
        last_record,
        end_lsn,
        end_scn,
        reserved_end_lsn: end_lsn,
        reserved_end_scn: end_scn,
        next_log_id,
        accumulated_checksum,
        integrity: true,
        closed: false,
        io_in_progress: false,
        unflushed_appends: 0,
        pending_apply: BTreeMap::new(),
        read_retention: BTreeMap::new(),
        failed: None,
    })
}

fn reclaim_obsolete_segments(directory: &Path, manifest: &File, obsolete: &[u64]) {
    if obsolete.is_empty() {
        return;
    }
    // A valid slot from the previous process may still be dirty in the page cache.
    if let Err(error) = file_io::order_file_data(manifest) {
        tracing::warn!(
            path = %directory.display(), %error, "failed to sync WAL manifest before cleanup"
        );
        return;
    }
    let mut removed = false;
    for &id in obsolete {
        let path = segment_path(directory, id);
        match fs::remove_file(&path) {
            Ok(()) => removed = true,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
            Err(error) => tracing::warn!(
                path = %path.display(), %error, "failed to remove obsolete WAL segment"
            ),
        }
    }
    if removed {
        if let Err(error) = sync_directory_io(directory) {
            tracing::warn!(
                path = %directory.display(), %error, "failed to sync WAL segment removal"
            );
        }
    }
}

impl ManifestWriter {
    fn create(directory: &Path, manifest: &Manifest) -> Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(directory.join(INITIAL_MANIFEST))?;
        file.set_len(MANIFEST_FILE_SIZE as u64)?;
        let mut writer = Self {
            file,
            generation: 0,
        };
        writer.write(manifest)?;
        // Publish the first checksum-valid slot before create_state syncs
        // the directory. Subsequent updates alternate slots in place.
        let destination = directory.join(MANIFEST_FILE);
        if destination.try_exists()? {
            return Err(Error::Duplicate);
        }
        file_io::publish_file(&directory.join(INITIAL_MANIFEST), &destination)?;
        Ok(writer)
    }

    fn open(directory: &Path) -> Result<(Manifest, Self)> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(directory.join(MANIFEST_FILE))?;
        let (generation, manifest) = Self::read(&file)?;
        Ok((
            manifest,
            Self {
                file,
                generation,
            },
        ))
    }

    fn read(file: &File) -> Result<(u64, Manifest)> {
        if file.metadata()?.len() != MANIFEST_FILE_SIZE as u64 {
            return Err(Error::Corrupt);
        }
        let mut bytes = [0; MANIFEST_FILE_SIZE];
        file_io::read_exact_at(file, &mut bytes, 0)?;
        let first = Self::decode_slot(&bytes[..MANIFEST_SIZE]);
        let second = Self::decode_slot(&bytes[MANIFEST_SIZE..]);
        match (first, second) {
            (Some(first), Some(second)) => {
                if first.0 >= second.0 {
                    Ok(first)
                } else {
                    Ok(second)
                }
            }
            (Some(slot), None) | (None, Some(slot)) => Ok(slot),
            (None, None) => Err(Error::Corrupt),
        }
    }

    fn write(&mut self, manifest: &Manifest) -> Result<()> {
        let generation = self.generation.checked_add(1).ok_or(Error::Invalid)?;
        let bytes = Self::encode_slot(manifest, generation);
        let slot = self.generation % 2;
        file_io::write_all_at(&self.file, &bytes, slot * MANIFEST_SIZE as u64)?;
        // Order the checkpoint before removing the segments it supersedes.
        file_io::order_file_data(&self.file)?;
        self.generation = generation;
        Ok(())
    }

    fn encode_slot(manifest: &Manifest, generation: u64) -> [u8; MANIFEST_SIZE] {
        let mut bytes = [0; MANIFEST_SIZE];
        bytes[..8].copy_from_slice(MANIFEST_MAGIC);
        bytes[8..16].copy_from_slice(&manifest.base_lsn.to_le_bytes());
        bytes[16..24].copy_from_slice(&manifest.previous.prev_lsn.to_le_bytes());
        bytes[24..32].copy_from_slice(&manifest.previous.prev_scn.to_le_bytes());
        bytes[32..40].copy_from_slice(&manifest.previous.prev_log_id.to_le_bytes());
        bytes[40..48].copy_from_slice(&manifest.previous.prev_accumulated_checksum.to_le_bytes());
        bytes[48..56].copy_from_slice(&manifest.ref_scn.to_le_bytes());
        bytes[56] = match manifest.segment_size {
            SegmentSize::Standard => 0,
            SegmentSize::Small => 1,
        };
        bytes[88..96].copy_from_slice(&generation.to_le_bytes());
        let checksum = crc64(&bytes[..96]);
        bytes[96..104].copy_from_slice(&checksum.to_le_bytes());
        bytes
    }

    fn decode_slot(bytes: &[u8]) -> Option<(u64, Manifest)> {
        if bytes.len() != MANIFEST_SIZE || bytes.get(..8) != Some(MANIFEST_MAGIC) {
            return None;
        }
        let generation = u64::from_le_bytes(bytes[88..96].try_into().unwrap());
        let checksum = u64::from_le_bytes(bytes[96..104].try_into().unwrap());
        if crc64(&bytes[..96]) != checksum {
            return None;
        }
        let number =
            |offset: usize| u64::from_le_bytes(bytes[offset..offset + 8].try_into().unwrap());
        let signed =
            |offset: usize| i64::from_le_bytes(bytes[offset..offset + 8].try_into().unwrap());
        let base_lsn = number(8);
        let previous = BaseInfo {
            curr_lsn: base_lsn,
            prev_lsn: number(16),
            prev_scn: number(24),
            prev_log_id: signed(32),
            prev_accumulated_checksum: number(40),
        };
        Some((
            generation,
            Manifest {
                segment_size: match bytes[56] {
                    0 => SegmentSize::Standard,
                    1 => SegmentSize::Small,
                    _ => return None,
                },
                base_lsn,
                previous,
                ref_scn: number(48),
            },
        ))
    }
}

fn read_append_tail(path: &Path, valid_length: u64) -> Result<Vec<u8>> {
    let tail_len = valid_length as usize % DIO_ALIGNMENT;
    if tail_len == 0 {
        return Ok(Vec::new());
    }
    let file = OpenOptions::new().read(true).open(path)?;
    let mut tail = zeroed_bytes(tail_len)?;
    file_io::read_exact_at(&file, &mut tail, valid_length - tail_len as u64)?;
    Ok(tail)
}

fn open_append_file(size: SegmentSize, id: u64, path: &Path, create: bool, tail: Vec<u8>) -> Result<AppendFile> {
    open_append_file_with_failure(size, id, path.to_path_buf(), create, tail).map_err(|failure| failure.code)
}

// Keep EOF at the last write so a partial append cannot look like a
// complete record followed by zero-filled preallocation. WasmFS has no
// physical reservation primitive and grows as writes arrive.
fn reserve_segment(file: &File, start: u64, size: SegmentSize) -> std::io::Result<()> {
    if start == size.physical_bytes() || cfg!(target_os = "emscripten") {
        return Ok(());
    }
    file_io::allocate(file, start..size.physical_bytes(), file_io::Allocation::ReserveKeepLength)
}

fn open_append_file_with_failure(
    size: SegmentSize,
    id: u64,
    path: PathBuf,
    create: bool,
    tail: Vec<u8>,
) -> std::result::Result<AppendFile, WriteFailure> {
    let mut options = OpenOptions::new();
    options
        .create_new(create)
        .read(true)
        .write(true);
    let file = file_io::open_data_synchronous_read_write_prefer_direct(&mut options, &path)
        .map_err(|error| WriteFailure::from_io(error, &path, "open segment"))?;
    let file = AppendFile { id, path, file, tail };
    if create {
        reserve_segment(&file.file, 0, size)
            .map_err(|error| WriteFailure::from_io(error, &file.path, "allocate segment"))?;
    }
    Ok(file)
}

impl AppendFile {
    fn publish(&mut self, directory: &Path) -> std::result::Result<(), WriteFailure> {
        file_io::order_file_writes(&self.file)
            .map_err(|error| WriteFailure::from_io(error, &self.path, "fsync segment"))?;
        let path = segment_path(directory, self.id);
        match fs::symlink_metadata(&path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
            Err(error) => return Err(WriteFailure::from_io(error, &path, "check segment path")),
            Ok(_) => {
                return Err(WriteFailure::from_io(
                    std::io::ErrorKind::AlreadyExists.into(),
                    &path,
                    "publish segment",
                ));
            }
        }
        file_io::publish_file(&self.path, &path)
            .map_err(|error| WriteFailure::from_io(error, &path, "publish segment"))?;
        self.path = path;
        sync_directory_io(directory)
            .map_err(|error| WriteFailure::from_io(error, &self.path, "fsync directory"))?;
        file_io::order_device_writes(&self.file)
            .map_err(|error| WriteFailure::from_io(error, &self.path, "order segment publication"))
    }

    fn write<'a>(
        &mut self,
        start: u64,
        length: usize,
        pieces: impl Iterator<Item = &'a [u8]>,
    ) -> std::result::Result<(), WriteFailure> {
        let prefix_len = self.tail.len();
        let aligned_start = start
            .checked_sub(prefix_len as u64)
            .filter(|offset| *offset % DIO_ALIGNMENT as u64 == 0)
            .ok_or_else(|| WriteFailure::new(Error::Invalid, "align segment write"))?;
        let logical_len = prefix_len
            .checked_add(length)
            .ok_or_else(|| WriteFailure::new(Error::Invalid, "align segment write"))?;
        let write_len = logical_len
            .checked_add(DIO_ALIGNMENT - 1)
            .map(|len| len / DIO_ALIGNMENT * DIO_ALIGNMENT)
            .ok_or_else(|| WriteFailure::new(Error::Invalid, "align segment write"))?;
        let mut buffer = AlignedBuffer::zeroed(write_len, DIO_ALIGNMENT)
            .map_err(|_| WriteFailure::new(Error::NoMemory, "allocate aligned WAL buffer"))?;
        let output = buffer.as_mut_slice();
        output[..prefix_len].copy_from_slice(&self.tail);
        let mut offset = prefix_len;
        for piece in pieces {
            output[offset..offset + piece.len()].copy_from_slice(piece);
            offset += piece.len();
        }
        debug_assert_eq!(offset, logical_len);
        file_io::write_all_data_synchronous_at(&self.file, output, aligned_start)
            .map_err(|error| WriteFailure::from_io(error, &self.path, "write segment"))?;
        let tail_len = logical_len % DIO_ALIGNMENT;
        self.tail.clear();
        self.tail.try_reserve_exact(tail_len)
            .map_err(|_| WriteFailure::new(Error::NoMemory, "save segment tail"))?;
        self.tail.extend_from_slice(&output[logical_len - tail_len..logical_len]);
        Ok(())
    }
}

pub(crate) fn sync_directory(directory: &Path) -> Result<()> {
    Ok(sync_directory_io(directory)?)
}

#[cfg(unix)]
fn sync_directory_io(directory: &Path) -> std::io::Result<()> {
    file_io::Directory::open(directory)?.sync()
}

pub(crate) fn directory_is_empty(directory: &Path) -> Result<bool> {
    Ok(fs::read_dir(directory)?.next().transpose()?.is_none())
}

#[cfg(not(unix))]
fn sync_directory_io(_directory: &Path) -> std::io::Result<()> {
    Ok(())
}
