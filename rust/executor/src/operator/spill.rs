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

//! Temporary storage for signed rows, sorted runs and non-key byte payloads.

mod signed;
pub(super) use signed::SignedSpool;
mod runs;
pub(super) use runs::{Reader as RunReader, RunFile};

use std::sync::Arc;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::mem::size_of_val;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use column_batch::DataChunk;
use physical_plan::BoundSortKey;
use physical_expr::Error;
use sql_types::{RowLayout, SqlType};
use values::{ScalarValue, ScalarValueView};

use crate::operator::memory::retained_bytes;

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
    slot: u32,
    storage: i32,
    len: usize,
}

impl SortRow {
    pub(super) fn new(values: Vec<ScalarValue>, ordinal: usize) -> Self {
        Self {
            ordinal,
            data: RowData::Scalars {
                values: values.into_boxed_slice(),
                offset: 0,
                payloads: Box::default(),
            },
        }
    }

    pub(super) fn read_signed(
        batch: &DataChunk,
        layout: &RowLayout,
        position: usize,
        ordinal: usize,
    ) -> Result<Self, Error> {
        let mut values = Vec::new();
        values
            .try_reserve_exact(layout.len())
            .map_err(|_| Error::SpillMemory)?;
        for slot in 0..layout.len() {
            values.push(batch.value(layout, position, slot)?.as_i64()?);
        }
        Ok(Self {
            ordinal,
            data: RowData::Signed(values.into_boxed_slice()),
        })
    }

    pub(super) fn signed_values(&self) -> Option<&[Option<i64>]> {
        match &self.data {
            RowData::Signed(values) => Some(values),
            RowData::Scalars { .. } => None,
        }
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
            RowData::Scalars { values, .. } => {
                values.get(slot).ok_or(Error::InvalidRow)?.view(declaration)?
            }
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
            RowData::Scalars { values, payloads, .. } if payloads.is_empty() => Ok(values),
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

    /// The Arc header and restored bytes coexist with the payload directory.
    pub(super) fn restored_bytes(&self) -> usize {
        let retained = self.retained_bytes();
        match &self.data {
            RowData::Scalars { payloads, .. } => payloads.iter().fold(retained, |bytes, p| {
                bytes
                    .saturating_add(2 * size_of::<usize>())
                    .saturating_add(p.len)
            }),
            RowData::Signed(_) => retained,
        }
    }

    pub(super) fn spill(&mut self, file: &mut Spill, keys: &[BoundSortKey<'_>]) -> Result<(), Error> {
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
            .filter(|(slot, value)| eligible(*slot, value, keys))
            .count();
        if count == 0 {
            return Ok(());
        }
        let mut entries = Vec::new();
        entries
            .try_reserve_exact(count)
            .map_err(|_| Error::SpillMemory)?;
        *offset = file.length;
        for (slot, value) in values.iter_mut().enumerate() {
            if eligible(slot, value, keys) {
                let bytes = value.as_bytes()?.ok_or(Error::InvalidRow)?;
                file.append(bytes)?;
                entries.push(Payload {
                    slot: u32::try_from(slot).map_err(|_| Error::InvalidRow)?,
                    storage: value.column_storage_width(),
                    len: bytes.len(),
                });
                *value = ScalarValue::NULL;
            }
        }
        *payloads = entries.into_boxed_slice();
        Ok(())
    }

    pub(super) fn can_spill(&self, keys: &[BoundSortKey<'_>]) -> bool {
        matches!(&self.data, RowData::Scalars { values, .. }
            if values.iter().enumerate().any(|(slot, value)| eligible(slot, value, keys)))
    }

    pub(super) fn restore_payloads(
        &mut self,
        file: Option<&mut Spill>,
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
            let bytes = file.read(position, payload.len)?;
            position += payload.len as u64;
            let slot = payload.slot as usize;
            let declaration = layout
                .column(slot)
                .ok_or(Error::InvalidRow)?
                .sql_type
                .base_type();
            values[slot] = if payload.storage == 0 {
                ScalarValue::bytes(declaration, bytes)?
            } else {
                ScalarValue::stored_bytes(
                    declaration,
                    bytes,
                    payload.storage.unsigned_abs() as usize,
                    payload.storage < 0,
                )?
            };
        }
        *payloads = Box::default();
        Ok(())
    }
}

fn eligible(slot: usize, value: &ScalarValue, keys: &[BoundSortKey<'_>]) -> bool {
    // Keep the existing spill policy independent of the in-memory index layout.
    const MIN_SPILL_BYTES: usize = 33;
    matches!(value.as_bytes(), Ok(Some(bytes)) if bytes.len() >= MIN_SPILL_BYTES)
        // Raw bytes and the signed storage width cannot reconstruct a
        // polymorphic value's record or array descriptor.
        && !value.has_column_descriptor()
        && value.retained_payload_bytes() > size_of::<Payload>()
        && !keys.iter().any(|key| key.key.slot.0 == slot)
}

#[derive(Clone)]
pub(super) struct SpillBudget {
    limit: u64,
    used: Arc<AtomicU64>,
}

impl SpillBudget {
    pub(super) fn new(limit: u64) -> Self {
        Self {
            limit,
            used: Arc::default(),
        }
    }

    pub(super) fn capped(self, limit: u64) -> Self {
        Self { limit: self.limit.min(limit), ..self }
    }

    fn reserve(&self, bytes: u64) -> Result<(), Error> {
        self.used.try_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
            used.checked_add(bytes).filter(|n| *n <= self.limit)
        }).map_err(|_| Error::SpillLimit)?;
        Ok(())
    }

    fn release(&self, bytes: u64) {
        self.used.fetch_sub(bytes, Ordering::Relaxed);
    }
}

pub(super) struct Spill {
    file: Option<File>,
    path: Option<PathBuf>,
    budget: SpillBudget,
    length: u64,
}

fn io_error(error: io::Error) -> Error {
    Error::SpillIo(error.kind())
}

impl Spill {
    pub(super) fn create(budget: &SpillBudget) -> Result<Self, Error> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let directory = std::env::temp_dir();
        let mut options = OpenOptions::new();
        options.read(true).write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        loop {
            let serial = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = directory.join(format!("sort-{}-{serial}", std::process::id()));
            match options.open(&path) {
                Ok(file) => {
                    let mut spill = Self {
                        file: Some(file),
                        path: Some(path),
                        budget: budget.clone(),
                        length: 0,
                    };
                    if cfg!(unix) {
                        std::fs::remove_file(spill.path.as_ref().unwrap()).map_err(io_error)?;
                        spill.path = None;
                    }
                    return Ok(spill);
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(io_error(error)),
            }
        }
    }

    fn append(&mut self, bytes: &[u8]) -> Result<(), Error> {
        self.budget.reserve(bytes.len() as u64)?;
        self.length += bytes.len() as u64;
        self.file
            .as_mut()
            .ok_or(Error::InvalidRow)?
            .write_all(bytes)
            .map_err(io_error)?;
        Ok(())
    }

    fn read(&mut self, offset: u64, len: usize) -> Result<Arc<[u8]>, Error> {
        // The sort has reserved the final allocation. Read into it once,
        // using the same exact-size Arc construction as the run reader.
        let mut buffer: Arc<[u8]> = std::iter::repeat_n(0, len).collect();
        self.read_into(offset, Arc::get_mut(&mut buffer).ok_or(Error::InvalidRow)?)?;
        Ok(buffer)
    }

    fn read_into(&mut self, offset: u64, buffer: &mut [u8]) -> Result<(), Error> {
        let file = self.file.as_mut().ok_or(Error::InvalidRow)?;
        file.seek(SeekFrom::Start(offset)).map_err(io_error)?;
        file.read_exact(buffer).map_err(io_error)
    }
}

impl Drop for Spill {
    fn drop(&mut self) {
        drop(self.file.take());
        if let Some(path) = &self.path {
            let _ = std::fs::remove_file(path);
        }
        self.budget.release(self.length);
    }
}
