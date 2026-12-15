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

//! Temporary storage for byte payloads that do not participate in sort keys.

use std::cell::Cell;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::mem::size_of_val;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::plan::SortKey;
use scalar::{Error, LogicalType};
use values::{DataChunk, DataChunkWriter, ScalarValue, ScalarValueView};

use crate::memory::retained_bytes;

pub(super) struct SortRow {
    pub(super) ordinal: usize,
    data: RowData,
}

enum RowData {
    // Retain a common declaration once for a row of signed integer columns.
    // Option preserves NULL without reserving a full typed scalar per cell.
    Signed {
        declaration: LogicalType,
        values: Box<[Option<i64>]>,
    },
    Scalars {
        values: Box<[ScalarValue]>,
        offset: u64,
        payloads: Box<[Payload]>,
    },
}

// Payloads of one row are consecutive in the file. Their declarations stay
// in the vacated scalar slots, so only the row needs a file offset.
struct Payload {
    slot: usize,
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

    pub(super) fn from_chunk(
        chunk: &DataChunk,
        first_ordinal: usize,
    ) -> impl Iterator<Item = Result<Self, Error>> + '_ {
        let signed = chunk
            .column(0)
            .ok()
            .map(|c| c.logical_type())
            .filter(|first| {
                first.value_kind().is_signed_integer()
                    && (1..chunk.column_count())
                        .all(|i| chunk.column(i).is_ok_and(|c| c.logical_type() == *first))
            });
        (0..chunk.row_count()).map(move |row| Self::read(chunk, row, first_ordinal + row, signed))
    }

    fn read(
        chunk: &DataChunk,
        row: usize,
        ordinal: usize,
        signed: Option<&LogicalType>,
    ) -> Result<Self, Error> {
        let width = chunk.column_count();
        if let Some(declaration) = signed {
            let mut values = Vec::with_capacity(width);
            for slot in 0..width {
                values.push(chunk.column(slot)?.read_i64(row)?);
            }
            return Ok(Self {
                ordinal,
                data: RowData::Signed {
                    declaration: declaration.clone(),
                    values: values.into_boxed_slice(),
                },
            });
        }
        let mut values = Vec::with_capacity(width);
        for slot in 0..width {
            values.push(chunk.column(slot)?.get_value(row)?);
        }
        Ok(Self::new(values, ordinal))
    }

    pub(super) fn width(&self) -> usize {
        match &self.data {
            RowData::Signed { values, .. } => values.len(),
            RowData::Scalars { values, .. } => values.len(),
        }
    }

    // A non-null signed key is already range checked by its input vector.
    // Other layouts and NULL placement use the general SQL comparison.
    #[inline]
    pub(super) fn signed_key(&self, slot: usize) -> Option<i64> {
        match &self.data {
            RowData::Signed { values, .. } => values.get(slot).copied().flatten(),
            RowData::Scalars { .. } => None,
        }
    }

    #[inline]
    pub(super) fn get(&self, slot: usize) -> Result<ScalarValueView<'_>, Error> {
        Ok(match &self.data {
            RowData::Signed {
                declaration,
                values,
            } => match values.get(slot).ok_or(Error::InvalidRow)? {
                Some(value) => ScalarValueView::signed_with_type(declaration, *value)?,
                None => ScalarValueView::Null(declaration),
            },
            RowData::Scalars { values, .. } => values.get(slot).ok_or(Error::InvalidRow)?.view(),
        })
    }

    pub(super) fn retained_bytes(&self) -> usize {
        match &self.data {
            RowData::Signed { values, .. } => size_of_val(values.as_ref()),
            RowData::Scalars {
                values, payloads, ..
            } => {
                retained_bytes(values, values.len()).saturating_add(size_of_val(payloads.as_ref()))
            }
        }
    }

    pub(super) fn spill(&mut self, file: &mut Spill, keys: &[SortKey]) -> Result<(), Error> {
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
                    slot,
                    len: bytes.len(),
                });
                *value = ScalarValue::null(value.to_logical_type());
            }
        }
        *payloads = entries.into_boxed_slice();
        Ok(())
    }

    pub(super) fn can_spill(&self, keys: &[SortKey]) -> bool {
        matches!(&self.data, RowData::Scalars { values, .. }
            if values.iter().enumerate().any(|(slot, value)| eligible(slot, value, keys)))
    }

    fn restore_payloads(&mut self, file: Option<&mut Spill>) -> Result<(), Error> {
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
            let slot = &mut values[payload.slot];
            *slot = ScalarValue::bytes(&slot.to_logical_type(), bytes.into())?;
        }
        Ok(())
    }

    pub(super) fn write(
        mut self,
        file: Option<&mut Spill>,
        out: &mut DataChunkWriter,
        row: usize,
    ) -> Result<(), Error> {
        if self.width() != out.column_count() {
            return Err(Error::InvalidRow);
        }
        self.restore_payloads(file)?;
        if let RowData::Scalars { values, .. } = self.data {
            for (slot, value) in values.into_vec().into_iter().enumerate() {
                out.column(slot)?.set(row, value)?;
            }
        } else {
            for slot in 0..self.width() {
                out.column(slot)?.set_view(row, self.get(slot)?)?;
            }
        }
        Ok(())
    }
}

fn eligible(slot: usize, value: &ScalarValue, keys: &[SortKey]) -> bool {
    // Keep the existing spill policy independent of the in-memory index layout.
    const MIN_SPILL_BYTES: usize = 33;
    matches!(value.view(), ScalarValueView::Binary { bytes, .. } | ScalarValueView::Text { bytes, .. } if bytes.len() >= MIN_SPILL_BYTES)
        && value.retained_payload_bytes() > size_of::<Payload>()
        && !keys.iter().any(|key| key.slot.0 == slot)
}

pub(super) struct SpillBudget {
    limit: u64,
    used: Cell<u64>,
}

impl SpillBudget {
    pub(super) fn new(limit: u64) -> Self {
        Self {
            limit,
            used: Cell::new(0),
        }
    }

    fn reserve(&self, bytes: u64) -> Result<(), Error> {
        let used = self
            .used
            .get()
            .checked_add(bytes)
            .filter(|used| *used <= self.limit)
            .ok_or(Error::SpillLimit)?;
        self.used.set(used);
        Ok(())
    }

    fn release(&self, bytes: u64) {
        self.used.set(self.used.get() - bytes);
    }
}

pub(super) struct Spill<'a> {
    file: Option<File>,
    path: Option<PathBuf>,
    budget: &'a SpillBudget,
    length: u64,
}

fn io_error(error: io::Error) -> Error {
    Error::SpillIo(error.kind())
}

impl<'a> Spill<'a> {
    pub(super) fn create(budget: &'a SpillBudget) -> Result<Self, Error> {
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
                        budget,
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

    fn read(&mut self, offset: u64, len: usize) -> Result<Vec<u8>, Error> {
        let mut buffer = Vec::new();
        buffer
            .try_reserve_exact(len)
            .map_err(|_| Error::SpillMemory)?;
        buffer.resize(len, 0);
        let file = self.file.as_mut().ok_or(Error::InvalidRow)?;
        file.seek(SeekFrom::Start(offset)).map_err(io_error)?;
        file.read_exact(&mut buffer).map_err(io_error)?;
        Ok(buffer)
    }
}

impl Drop for Spill<'_> {
    fn drop(&mut self) {
        drop(self.file.take());
        if let Some(path) = &self.path {
            let _ = std::fs::remove_file(path);
        }
        self.budget.release(self.length);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use scalar::TextCollation;

    #[test]
    fn restore_keeps_declarations_nulls_order_and_arbitrary_bytes() {
        let text = TextCollation::C;
        let t = LogicalType::varchar(512, text);
        let b = LogicalType::blob(scalar::ValueKind::LongBlob).unwrap();
        let values = vec![
            ScalarValue::from_bytes(&t, "世界  ".repeat(24).as_bytes()).unwrap(),
            ScalarValue::null(t.clone()),
            ScalarValue::from_bytes(&b, &[0, 255].repeat(128)).unwrap(),
            ScalarValue::null(b),
        ];
        let mut row = SortRow::new(values.clone(), 73);
        let before = row.retained_bytes();
        let budget = SpillBudget::new(1024);
        let mut file = Spill::create(&budget).unwrap();
        row.spill(&mut file, &[]).unwrap();
        assert!(row.retained_bytes() < before);
        assert_eq!(row.ordinal, 73);
        row.restore_payloads(Some(&mut file)).unwrap();
        for (slot, value) in values.iter().enumerate() {
            let restored = row.get(slot).unwrap();
            assert_eq!(restored.to_logical_type(), value.to_logical_type());
            assert_eq!(restored, value.view());
        }
        drop(file);
        assert_eq!(budget.used.get(), 0);
    }
}
