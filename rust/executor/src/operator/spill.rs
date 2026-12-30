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

//! Temporary storage for operator spill.
//!
//! The store owns a temporary directory and a statement-level quota. Each
//! partition owns one file (created on its first write), a block-sized
//! write buffer and a sequential reader. Sort uses raw payload bytes
//! (`append`/`read_at`); hash operators use `append_row`/`next_row` with
//! the row codec.

mod codec;
mod partition;
mod run;

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::mem::size_of_val;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Instant;

use physical_expr::Error;
use physical_plan::BoundSortKey;
use sql_types::{RowLayout, SqlType};
use values::{ScalarValue, ScalarValueView};

use crate::operator::memory::retained_bytes;

pub(crate) use codec::RowCodec;
pub(crate) use partition::{PartitionMeta, PartitionSpec};
pub(crate) use run::{MergeHeap, RunReader, RunWriter};

/// Block size for spill files. Kept as a code constant because PostgreSQL
/// does not expose an equivalent GUC.
pub(super) const SPILL_BLOCK_SIZE: usize = 64 * 1024;

pub(super) struct SortRow {
    pub(super) ordinal: usize,
    data: RowData,
}

enum RowData {
    // The sort's input layout supplies the declaration for each signed slot.
    Signed(Box<[Option<i64>]>),
    Scalars {
        values: Box<[ScalarValue]>,
        offset: u64,
        payloads: Box<[Payload]>,
    },
}

// Payloads of one row are consecutive in the file. The payload entries mark
// which slots to restore, and only the row needs a file offset.
struct Payload {
    slot: usize,
    len: usize,
}

impl SortRow {
    pub(super) fn new(
        values: Vec<ScalarValue>,
        ordinal: usize,
        signed: bool,
    ) -> Result<Self, Error> {
        let data = if signed {
            RowData::Signed(
                values
                    .iter()
                    .map(ScalarValue::as_i64)
                    .collect::<Result<_, _>>()?,
            )
        } else {
            RowData::Scalars {
                values: values.into_boxed_slice(),
                offset: 0,
                payloads: Box::default(),
            }
        };
        Ok(Self { ordinal, data })
    }

    // A non-null signed key is already range checked by its SQL declaration.
    // Other layouts and NULL placement use the general comparison.
    #[inline]
    pub(super) fn signed_key(&self, slot: usize) -> Option<i64> {
        match &self.data {
            RowData::Signed(values) => values.get(slot).copied().flatten(),
            RowData::Scalars { .. } => None,
        }
    }

    #[inline]
    pub(super) fn get<'a>(
        &'a self,
        slot: usize,
        declaration: &'a SqlType,
    ) -> Result<ScalarValueView<'a>, Error> {
        Ok(match &self.data {
            RowData::Signed(values) => match values.get(slot).ok_or(Error::InvalidRow)? {
                Some(value) => ScalarValueView::signed_with_type(declaration, *value)?,
                None => ScalarValueView::Null(declaration),
            },
            RowData::Scalars { values, .. } => values
                .get(slot)
                .ok_or(Error::InvalidRow)?
                .view(declaration)?,
        })
    }

    /// Spill leaves all sort keys in place, but may have cleared other slots.
    pub(super) fn key_columns(&self) -> Option<&[ScalarValue]> {
        match &self.data {
            RowData::Scalars { values, .. } => Some(values),
            RowData::Signed(_) => None,
        }
    }

    /// Borrow a row retained in its original form for another grouping pass.
    pub(super) fn values(&self) -> Result<&[ScalarValue], Error> {
        match &self.data {
            RowData::Scalars {
                values, payloads, ..
            } if payloads.is_empty() => Ok(values),
            _ => Err(Error::InvalidProgram),
        }
    }

    pub(super) fn retained_bytes(&self) -> usize {
        match &self.data {
            RowData::Signed(values) => size_of_val(values.as_ref()),
            RowData::Scalars {
                values, payloads, ..
            } => {
                retained_bytes(values, values.len()).saturating_add(size_of_val(payloads.as_ref()))
            }
        }
    }

    pub(super) fn spill(
        &mut self,
        file: &mut SpillPartition,
        keys: &[BoundSortKey<'_>],
        layout: &RowLayout,
    ) -> Result<(), Error> {
        let RowData::Scalars {
            values,
            offset,
            payloads,
        } = &mut self.data
        else {
            return Ok(());
        };
        let count = values
            .iter()
            .enumerate()
            .filter(|(slot, value)| eligible(*slot, value, keys, layout))
            .count();
        if count == 0 {
            return Ok(());
        }
        let mut entries = Vec::new();
        entries
            .try_reserve_exact(count)
            .map_err(|_| Error::SpillMemory)?;
        *offset = file.length();
        for (slot, value) in values.iter_mut().enumerate() {
            if eligible(slot, value, keys, layout) {
                let bytes = value.as_bytes()?.ok_or(Error::InvalidRow)?;
                file.append(bytes)?;
                entries.push(Payload {
                    slot,
                    len: bytes.len(),
                });
                *value = ScalarValue::NULL;
            }
        }
        *payloads = entries.into_boxed_slice();
        Ok(())
    }

    pub(super) fn can_spill(&self, keys: &[BoundSortKey<'_>], layout: &RowLayout) -> bool {
        matches!(&self.data, RowData::Scalars { values, .. }
            if values.iter().enumerate().any(|(slot, value)| eligible(slot, value, keys, layout)))
    }

    fn restore_payloads(
        &mut self,
        file: Option<&mut SpillPartition>,
        layout: &RowLayout,
    ) -> Result<(), Error> {
        let RowData::Scalars {
            values,
            offset,
            payloads,
        } = &mut self.data
        else {
            return Ok(());
        };
        if payloads.is_empty() {
            return Ok(());
        }
        let file = file.ok_or(Error::InvalidRow)?;
        let mut position = *offset;
        for payload in payloads.iter() {
            let bytes = file.read_at(position, payload.len)?;
            position += payload.len as u64;
            let column = layout.column(payload.slot).ok_or(Error::InvalidRow)?;
            let slot = &mut values[payload.slot];
            *slot = ScalarValue::bytes(&column.sql_type, bytes.into())?;
        }
        Ok(())
    }

    pub(super) fn into_values(
        mut self,
        file: Option<&mut SpillPartition>,
        layout: &RowLayout,
    ) -> Result<Vec<ScalarValue>, Error> {
        self.restore_payloads(file, layout)?;
        match self.data {
            RowData::Scalars { values, .. } => Ok(values.into_vec()),
            RowData::Signed(values) => Ok(values
                .into_vec()
                .into_iter()
                .map(|value| value.map_or(ScalarValue::NULL, ScalarValue::bigint))
                .collect()),
        }
    }
}

fn eligible(
    slot: usize,
    value: &ScalarValue,
    keys: &[BoundSortKey<'_>],
    layout: &RowLayout,
) -> bool {
    // Keep the existing spill policy independent of the in-memory index layout.
    const MIN_SPILL_BYTES: usize = 33;
    let Some(column) = layout.column(slot) else {
        return false;
    };
    // Only plain text/binary payloads are safe to restore with
    // `ScalarValue::bytes`. Arrays, records, json, enums and decimals stay
    // in memory; pglz-compressed bytes need their storage tag and are not
    // spillable through this path.
    if !(column.sql_type.is_text() || column.sql_type.is_binary_string()) {
        return false;
    }
    if value.is_pglz() {
        return false;
    }
    if value.record_type().is_some()
        || value.array_type().is_some()
        || value.record_array_types().is_some()
    {
        return false;
    }
    matches!(value.as_bytes(), Ok(Some(bytes)) if bytes.len() >= MIN_SPILL_BYTES)
        && value.retained_payload_bytes() > size_of::<Payload>()
        && !keys.iter().any(|key| key.key.slot.0 == slot)
}

/// Statement-level spill byte accounting. The counter is shared by every
/// partition and every parallel participant.
#[derive(Clone)]
pub(crate) struct SpillQuota {
    limit: u64,
    used: Arc<AtomicU64>,
}

impl SpillQuota {
    pub fn new(limit: u64) -> Self {
        Self {
            limit,
            used: Arc::default(),
        }
    }

    /// Share this quota's counter under a tighter limit. The statement's
    /// participants all see the bytes the others wrote, so the total stays
    /// within the statement's `temp_file_limit`, as one process does.
    pub(super) fn capped(self, limit: u64) -> Self {
        Self {
            limit: self.limit.min(limit),
            ..self
        }
    }

    fn reserve(&self, bytes: u64) -> Result<(), Error> {
        self.used
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                used.checked_add(bytes).filter(|n| *n <= self.limit)
            })
            .map_err(|_| Error::SpillLimit(self.limit))?;
        Ok(())
    }

    fn release(&self, bytes: u64) {
        // Releasing more than was reserved is an accounting bug; clamp so a
        // production build still drops the partition instead of wrapping.
        let released = self
            .used
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                used.checked_sub(bytes)
            })
            .is_ok();
        debug_assert!(released, "spill quota released more than it reserved");
    }
}

/// Every temporary file the store finished, with its size, for
/// PostgreSQL's `log_temp_files` and `pg_stat_database`. The session
/// drains the list after each statement; it is bounded by the number of
/// files the statement created. The I/O counters live on the partitions.
#[derive(Default)]
pub(crate) struct SpillMetrics {
    closed_files: std::sync::Mutex<Vec<(PathBuf, u64)>>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct SpillStats {
    pub bytes_written: u64,
    pub bytes_read: u64,
    pub rows_written: u64,
    pub rows_read: u64,
    pub write_time_ns: u64,
    pub read_time_ns: u64,
    pub partitions: usize,
    pub runs: usize,
    pub merge_passes: u32,
    pub spilled: bool,
    /// Temporary files created; PostgreSQL's database-level `temp_files`.
    pub files_created: u64,
}

impl SpillMetrics {
    /// Files finished since the last call, as `(path, bytes)`.
    pub fn take_closed_files(&self) -> Vec<(PathBuf, u64)> {
        self.closed_files
            .lock()
            .map(|mut files| std::mem::take(&mut *files))
            .unwrap_or_default()
    }
}

/// Most descriptors a statement keeps open at once. PostgreSQL bounds the
/// same thing with `max_files_per_process`; this is an implementation
/// constant, not a setting.
pub(super) const SPILL_MAX_OPEN_FILES: usize = 64;

/// A statement-level spill store. It owns the temporary directory, the
/// shared metrics and a least-recently-used pool of open descriptors, so
/// a hash aggregation with hundreds of partitions still uses at most
/// `SPILL_MAX_OPEN_FILES` files at a time. v1 keeps one file per partition;
/// a shared block file with 1GB segments is left for v2.
pub(crate) struct SpillStore {
    dir: PathBuf,
    metrics: Arc<SpillMetrics>,
    files: Arc<Mutex<FilePool>>,
}

/// Open files, least recently used first. Write buffers live in the
/// partitions, so closing a descriptor here never loses buffered bytes.
struct FilePool {
    open: Vec<(PathBuf, File)>,
}

impl FilePool {
    fn use_file<R>(
        &mut self,
        path: &Path,
        io: impl FnOnce(&mut File) -> Result<R, Error>,
    ) -> Result<R, Error> {
        let index = match self.open.iter().position(|(open, _)| open == path) {
            Some(index) => {
                let entry = self.open.remove(index);
                self.open.push(entry);
                self.open.len() - 1
            }
            None => {
                // Release the least recently used descriptor before opening
                // the new one, so a full pool never hits the process limit.
                if self.open.len() >= SPILL_MAX_OPEN_FILES {
                    self.open.remove(0);
                }
                let mut options = OpenOptions::new();
                // Partitions create their file lazily, on the first write.
                options.read(true).write(true).create(true);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::OpenOptionsExt;
                    options.mode(0o600);
                }
                let file = options.open(path).map_err(io_error)?;
                self.open.push((path.to_path_buf(), file));
                self.open.len() - 1
            }
        };
        io(&mut self.open[index].1)
    }

    fn close(&mut self, path: &Path) {
        self.open.retain(|(open, _)| open != path);
    }
}

fn pool_error<T>(_: std::sync::PoisonError<T>) -> Error {
    Error::InvalidProgram
}

impl SpillStore {
    /// Create a store without touching the filesystem. The directory is
    /// created lazily by the first partition, so a statement that never
    /// spills never pays an I/O or permission error.
    pub fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            metrics: Arc::default(),
            files: Arc::new(Mutex::new(FilePool { open: Vec::new() })),
        }
    }

    /// Files finished since the last call, as `(path, bytes)`.
    pub fn take_closed_files(&self) -> Vec<(PathBuf, u64)> {
        self.metrics.take_closed_files()
    }

    pub fn create_partition(&self, quota: &SpillQuota) -> Result<SpillPartition, Error> {
        self.create_partition_buffered(quota, SPILL_BLOCK_SIZE)
    }

    /// Create a partition whose write buffer holds `write_buffer` bytes.
    /// Operators with many partitions pass a smaller buffer so the total
    /// buffered stays close to one block.
    pub fn create_partition_buffered(
        &self,
        quota: &SpillQuota,
        write_buffer: usize,
    ) -> Result<SpillPartition, Error> {
        // A process-wide serial and the pid make the name unique in the
        // directory, which every session of this instance shares. The file
        // itself is created by the first write, so the many partitions of a
        // hash operator cost no file, buffer or descriptor until a row
        // actually lands in them. The directory is created with it.
        static SERIAL: AtomicU64 = AtomicU64::new(0);
        let serial = SERIAL.fetch_add(1, Ordering::Relaxed);
        let path = self
            .dir
            .join(format!("pgsql_tmp{}.{}", std::process::id(), serial));
        Ok(SpillPartition {
            path,
            dir: self.dir.clone(),
            files: self.files.clone(),
            quota: quota.clone(),
            metrics: self.metrics.clone(),
            length: 0,
            rows: 0,
            written: 0,
            read: 0,
            rows_written: 0,
            rows_read: 0,
            write_time_ns: 0,
            read_time_ns: 0,
            write_buf: Vec::new(),
            write_buffer: write_buffer.max(1),
            scratch: Vec::new(),
            created: false,
        })
    }
}

/// Whole input rows split across hash partitions by a spilled hash
/// operator: one file per partition and the codec every row goes through.
pub(crate) struct SpilledRows {
    spec: PartitionSpec,
    codec: RowCodec,
    partitions: Vec<SpillPartition>,
    meta: Vec<PartitionMeta>,
}

impl SpilledRows {
    pub fn open(
        store: &SpillStore,
        quota: &SpillQuota,
        layout: &RowLayout,
        spec: PartitionSpec,
    ) -> Result<Self, Error> {
        // Smaller write buffers per partition keep the total buffered near
        // one block, whatever the partition count.
        let buffer = (SPILL_BLOCK_SIZE / spec.count()).clamp(8 * 1024, SPILL_BLOCK_SIZE);
        let mut partitions = Vec::with_capacity(spec.count());
        for _ in 0..spec.count() {
            partitions.push(store.create_partition_buffered(quota, buffer)?);
        }
        Ok(Self {
            spec,
            codec: RowCodec::new(layout.clone()),
            meta: vec![PartitionMeta::default(); spec.count()],
            partitions,
        })
    }

    /// Write `row` to the partition its key hash selects.
    pub fn write(&mut self, row: &[ScalarValue], hash: u32) -> Result<(), Error> {
        let partition = self.spec.partition_of(hash);
        self.partitions[partition].append_row(&self.codec, row)?;
        self.meta[partition].rows += 1;
        Ok(())
    }

    /// Finish every file and hand back the partitions with their metadata.
    pub fn into_partitions(
        mut self,
    ) -> Result<Vec<(SpillPartition, PartitionMeta, PartitionSpec)>, Error> {
        for partition in &mut self.partitions {
            partition.finish_writes()?;
        }
        let spec = self.spec;
        Ok(self
            .partitions
            .into_iter()
            .zip(self.meta)
            .map(|(partition, meta)| (partition, meta, spec))
            .collect())
    }
}

/// One spilled partition. Writes are buffered and flushed sequentially;
/// reads use `seek + read_exact` at a logical offset through the store's
/// file pool. Every byte in the file is charged to `temp_file_limit` until
/// the partition is dropped, as PostgreSQL counts its temporary files.
pub(crate) struct SpillPartition {
    path: PathBuf,
    dir: PathBuf,
    files: Arc<Mutex<FilePool>>,
    quota: SpillQuota,
    metrics: Arc<SpillMetrics>,
    length: u64,
    rows: u64,
    written: u64,
    read: u64,
    rows_written: u64,
    rows_read: u64,
    write_time_ns: u64,
    read_time_ns: u64,
    // Allocated on the first small append and freed by `finish_writes`, so
    // a run that is only being merged does not hold a block per file.
    write_buf: Vec<u8>,
    write_buffer: usize,
    // Encoded row of the pending `append_row`, freed by `finish_writes`.
    scratch: Vec<u8>,
    // Set when the file was created by the first write. Partitions that
    // never received a row leave no file to log or remove.
    created: bool,
}

impl SpillPartition {
    pub fn length(&self) -> u64 {
        self.length
    }

    fn count_row_written(&mut self) {
        self.rows += 1;
        self.rows_written += 1;
    }

    fn count_row_read(&mut self) {
        self.rows_read += 1;
    }

    /// Append raw bytes. Sort payload spill uses this path.
    pub fn append(&mut self, bytes: &[u8]) -> Result<(), Error> {
        let reserved = bytes.len() as u64;
        self.quota.reserve(reserved)?;
        if let Err(error) = self.append_unchecked(bytes) {
            // The failed append did not advance `length`; release the bytes
            // reserved for it so a later Drop does not leak quota.
            self.quota.release(reserved);
            return Err(error);
        }
        Ok(())
    }

    fn append_unchecked(&mut self, bytes: &[u8]) -> Result<(), Error> {
        let start = Instant::now();
        self.create_file()?;
        if bytes.len() >= self.write_buffer {
            self.flush()?;
            self.write_at(self.length, bytes)?;
        } else {
            if self.write_buf.capacity() == 0 {
                self.write_buf
                    .try_reserve_exact(self.write_buffer)
                    .map_err(|_| Error::SpillMemory)?;
            }
            if self.write_buf.len().saturating_add(bytes.len()) > self.write_buffer {
                self.flush()?;
            }
            self.write_buf.extend_from_slice(bytes);
        }
        self.length += bytes.len() as u64;
        self.written += bytes.len() as u64;
        self.write_time_ns += start.elapsed().as_nanos() as u64;
        Ok(())
    }

    fn write_at(&self, offset: u64, bytes: &[u8]) -> Result<(), Error> {
        let mut pool = self.files.lock().map_err(pool_error)?;
        pool.use_file(&self.path, |file| {
            file.seek(SeekFrom::Start(offset)).map_err(io_error)?;
            file.write_all(bytes).map_err(io_error)
        })
    }

    /// Create the directory and account the file the first write opens.
    fn create_file(&mut self) -> Result<(), Error> {
        if self.created {
            return Ok(());
        }
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(&self.dir).map_err(io_error)?;
        self.files
            .lock()
            .map_err(pool_error)?
            .use_file(&self.path, |_| Ok(()))?;
        self.created = true;
        Ok(())
    }

    /// Append one encoded row with a length prefix. Hash operators use this.
    pub fn append_row(&mut self, codec: &RowCodec, row: &[ScalarValue]) -> Result<(), Error> {
        self.scratch.clear();
        codec.encode(row, &mut self.scratch)?;
        let len = u32::try_from(self.scratch.len()).map_err(|_| Error::SpillRowTooLarge)?;
        // Both parts are charged before any byte moves, so a row that does
        // not fit the quota leaves neither a prefix nor a payload behind.
        let reserved = 4 + self.scratch.len() as u64;
        self.quota.reserve(reserved)?;
        let before = self.length;
        let bytes = std::mem::take(&mut self.scratch);
        let prefix = len.to_le_bytes();
        let written = self
            .append_unchecked(&prefix)
            .and_then(|()| self.append_unchecked(&bytes));
        self.scratch = bytes;
        self.scratch.clear();
        if let Err(error) = written {
            // A failed I/O leaves the bytes `length` did not advance
            // charged to nobody; Drop releases the rest with `length`.
            self.quota.release(reserved - (self.length - before));
            return Err(error);
        }
        self.count_row_written();
        Ok(())
    }

    fn flush(&mut self) -> Result<(), Error> {
        if self.write_buf.is_empty() {
            return Ok(());
        }
        // The buffered bytes end at `length`: `append` counts them when
        // they enter the buffer, not when they reach the file.
        let offset = self.length - self.write_buf.len() as u64;
        self.write_at(offset, &self.write_buf)?;
        self.write_buf.clear();
        Ok(())
    }

    pub fn finish_writes(&mut self) -> Result<(), Error> {
        self.flush()?;
        self.write_buf = Vec::new();
        self.scratch = Vec::new();
        Ok(())
    }

    /// Random read at a logical offset. Sort payload restore uses this.
    pub fn read_at(&mut self, offset: u64, len: usize) -> Result<Vec<u8>, Error> {
        let mut buffer = Vec::new();
        buffer
            .try_reserve_exact(len)
            .map_err(|_| Error::SpillMemory)?;
        buffer.resize(len, 0);
        self.read_exact_at(offset, &mut buffer)?;
        Ok(buffer)
    }

    pub fn read_exact_at(&mut self, offset: u64, buffer: &mut [u8]) -> Result<(), Error> {
        if !self.write_buf.is_empty() {
            self.flush()?;
        }
        let end = offset
            .checked_add(buffer.len() as u64)
            .ok_or(Error::InvalidRow)?;
        if end > self.length {
            return Err(Error::InvalidRow);
        }
        let start = Instant::now();
        let mut pool = self.files.lock().map_err(pool_error)?;
        pool.use_file(&self.path, |file| {
            file.seek(SeekFrom::Start(offset)).map_err(io_error)?;
            file.read_exact(buffer).map_err(io_error)
        })?;
        self.read += buffer.len() as u64;
        self.read_time_ns += start.elapsed().as_nanos() as u64;
        Ok(())
    }

    /// Sequential reader for partitions written with `append_row`.
    pub fn reader(&mut self) -> Result<SpillReader<'_>, Error> {
        self.flush()?;
        Ok(SpillReader {
            partition: self,
            pos: 0,
        })
    }

    /// This file's I/O so far, without run or partition counts.
    fn counters(&self) -> SpillStats {
        SpillStats {
            bytes_written: self.written,
            bytes_read: self.read,
            rows_written: self.rows_written,
            rows_read: self.rows_read,
            write_time_ns: self.write_time_ns,
            read_time_ns: self.read_time_ns,
            ..SpillStats::default()
        }
    }

    pub fn summary(&self) -> SpillStats {
        SpillStats {
            partitions: usize::from(self.created),
            spilled: self.length != 0,
            files_created: u64::from(self.created),
            ..self.counters()
        }
    }
}

impl Drop for SpillPartition {
    fn drop(&mut self) {
        if self.created {
            let _ = self.flush();
            if let Ok(mut pool) = self.files.lock() {
                pool.close(&self.path);
            }
            let _ = std::fs::remove_file(&self.path);
            if let Ok(mut closed) = self.metrics.closed_files.lock() {
                closed.push((self.path.clone(), self.length));
            }
        }
        self.quota.release(self.length);
    }
}

pub(crate) struct SpillReader<'a> {
    partition: &'a mut SpillPartition,
    pos: u64,
}

impl SpillReader<'_> {
    pub fn next_row(&mut self, codec: &RowCodec) -> Result<Option<Vec<ScalarValue>>, Error> {
        if self.pos >= self.partition.length {
            return Ok(None);
        }
        let mut len_bytes = [0u8; 4];
        self.partition.read_exact_at(self.pos, &mut len_bytes)?;
        let len = u64::from(u32::from_le_bytes(len_bytes));
        let remaining = self
            .partition
            .length
            .checked_sub(self.pos + 4)
            .ok_or(Error::InvalidRow)?;
        if len > remaining {
            return Err(Error::InvalidRow);
        }
        let len = usize::try_from(len).map_err(|_| Error::InvalidRow)?;
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(len)
            .map_err(|_| Error::SpillMemory)?;
        bytes.resize(len, 0);
        self.partition.read_exact_at(self.pos + 4, &mut bytes)?;
        self.pos += 4 + len as u64;
        self.partition.count_row_read();
        Ok(Some(codec.decode(&bytes)?))
    }
}

fn io_error(error: io::Error) -> Error {
    Error::SpillIo(error.kind())
}
