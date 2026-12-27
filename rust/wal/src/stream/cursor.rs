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

//! Entry and group views over validated WAL records.

use super::{ImportedGroup, RecordMeta, State, Stream, StreamInner, ValidatedRecord};
use crate::format::{Error, Result, ENTRY_HEADER_SIZE, GROUP_HEADER_SIZE};
use std::sync::{Arc, MutexGuard};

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

/// An entry and its containing group in one WAL stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EntryPosition {
    lsn: u64,
    group_lsn: u64,
}

// Group readers only need the raw bytes and group header. Entry readers
// retain the validated index for the lifetime of this group.
enum Current {
    Empty,
    Group {
        meta: RecordMeta,
        bytes: Vec<u8>,
    },
    Entry {
        record: ValidatedRecord,
        index: usize,
    },
}

pub struct Cursor {
    inner: Arc<StreamInner>,
    next_lsn: u64,
    group_mode: bool,
    current: Current,
    zero_padding_before: u32,
    next_min_scn: u64,
    seek_required: bool,
}

impl Stream {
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
            current: Current::Empty,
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
        self.current = Current::Empty;
        self.next_min_scn = 0;
        self.zero_padding_before = 0;
        self.seek_required = true;
        Ok(())
    }

    fn select(&mut self, record: ValidatedRecord, index: usize) {
        self.next_lsn = record.meta.end_lsn();
        self.current = if self.group_mode {
            Current::Group {
                meta: record.meta,
                bytes: record.bytes,
            }
        } else {
            Current::Entry { record, index }
        };
        self.next_min_scn = 0;
        self.seek_required = false;
    }

    /// Capture the exact position of the entry most recently returned by this cursor.
    pub fn entry_position(&self) -> Option<EntryPosition> {
        let Current::Entry { record, index } = &self.current else {
            return None;
        };
        Some(EntryPosition {
            lsn: record.entries[*index].lsn,
            group_lsn: record.meta.lsn,
        })
    }

    /// Load a known entry from this stream without scanning earlier groups.
    pub fn seek_entry(&mut self, position: EntryPosition) -> Result<()> {
        if self.group_mode {
            return Err(Error::Invalid);
        }
        let record = {
            let state = self.lock()?;
            state.check_open()?;
            if position.group_lsn < state.manifest.base_lsn {
                return Err(Error::OutLower);
            }
            state.read_record(position.group_lsn)?
        };
        if record.meta.header.padding {
            return Err(Error::Partial);
        }
        let index = record.entry_index(position.lsn)?;
        self.select(record, index);
        self.zero_padding_before = 0;
        Ok(())
    }

    pub fn next(&mut self, replayable_point: u64) -> Result<Next> {
        self.zero_padding_before = 0;
        if let Current::Entry { record, index } = &mut self.current {
            if let Some(entry) = record.entries.get(*index + 1) {
                if entry.header.scn > replayable_point {
                    self.next_min_scn = entry.header.scn;
                    return Ok(Next::BlockedByReplayablePoint);
                }
                *index += 1;
                self.next_min_scn = 0;
                return Ok(Next::Entry);
            }
        }
        loop {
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
                    self.current = Current::Empty;
                    continue;
                }
                if next_lsn == state.end_lsn {
                    return Ok(Next::End);
                }
                (next_lsn, remaining as u32)
            } else {
                (self.next_lsn, 0)
            };
            let record = if self.seek_required {
                state.find_record(read_lsn)?
            } else {
                match state.read_record(read_lsn) {
                    Ok(record) => record,
                    Err(Error::OutUpper) => return Err(Error::Partial),
                    Err(error) => return Err(error),
                }
            };
            drop(state);
            if self.group_mode {
                if read_lsn != record.meta.lsn {
                    return Err(Error::Partial);
                }
                self.select(record, 0);
                self.zero_padding_before = zero_padding_before;
                return Ok(Next::Entry);
            }

            let index = if read_lsn == record.meta.lsn {
                0
            } else {
                record.entry_index(read_lsn)?
            };
            // Validation guarantees that padding covers the entire group.
            if record.meta.header.padding {
                self.current = Current::Empty;
                self.next_lsn = record.meta.end_lsn();
                continue;
            }
            let scn = record.entries[index].header.scn;
            if scn > replayable_point {
                self.next_min_scn = scn;
                return Ok(Next::BlockedByReplayablePoint);
            }
            self.select(record, index);
            return Ok(Next::Entry);
        }
    }

    pub fn bytes(&self) -> &[u8] {
        match &self.current {
            Current::Empty => &[],
            Current::Group { bytes, .. } => bytes,
            Current::Entry { record, .. } => &record.bytes,
        }
    }

    pub fn payload(&self) -> &[u8] {
        match &self.current {
            Current::Empty => &[],
            Current::Group { bytes, .. } => &bytes[GROUP_HEADER_SIZE..],
            Current::Entry { record, index } => {
                let entry = &record.entries[*index];
                let start = GROUP_HEADER_SIZE + entry.offset + ENTRY_HEADER_SIZE;
                &record.bytes[start..start + entry.header.data_len as usize]
            }
        }
    }

    pub fn payload_len(&self) -> usize {
        self.payload().len()
    }

    pub fn lsn(&self) -> u64 {
        match &self.current {
            Current::Empty => 0,
            Current::Group { meta, .. } => meta.lsn,
            Current::Entry { record, index } => record.entries[*index].lsn,
        }
    }

    pub fn end_lsn(&self) -> u64 {
        match &self.current {
            Current::Empty => 0,
            Current::Group { meta, .. } => meta.end_lsn(),
            Current::Entry { record, index } => {
                let entry = &record.entries[*index];
                entry.lsn + ENTRY_HEADER_SIZE as u64 + entry.header.data_len as u64
            }
        }
    }

    pub fn next_lsn(&self) -> u64 {
        self.next_lsn
    }

    pub fn scn(&self) -> u64 {
        match &self.current {
            Current::Empty => 0,
            Current::Group { meta, .. } => meta.header.max_scn,
            Current::Entry { record, index } => record.entries[*index].header.scn,
        }
    }

    pub fn log_id(&self) -> i64 {
        match &self.current {
            Current::Group { meta, .. } => meta.header.log_id,
            _ => 0,
        }
    }

    pub fn committed_end_lsn(&self) -> u64 {
        match &self.current {
            Current::Group { meta, .. } => meta.header.committed_end_lsn,
            _ => 0,
        }
    }

    pub fn accumulated_checksum(&self) -> u64 {
        match &self.current {
            Current::Empty => 0,
            Current::Group { meta, .. } => meta.header.accumulated_checksum,
            Current::Entry { record, index } => record.entries[*index].header.data_checksum,
        }
    }

    pub fn padding(&self) -> bool {
        matches!(&self.current, Current::Group { meta, .. } if meta.header.padding)
    }

    pub fn zero_padding_before(&self) -> u32 {
        self.zero_padding_before
    }

    pub fn next_min_scn(&self) -> u64 {
        self.next_min_scn
    }
}
