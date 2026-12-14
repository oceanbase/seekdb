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
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::plan::SortKey;
use row_data::{TypedValue,ScalarView};
use scalar::{Error, LogicalType};

use crate::memory::row_bytes;

pub(super) struct SortRow {
    pub(crate) values: Vec<TypedValue>,
    pub(super) ordinal: usize,
    payloads: Vec<Payload>,
}

struct Payload {
    slot: usize,
    offset: u64,
    len: usize,
    declaration: LogicalType,
}

impl SortRow {
    pub(super) fn new(values: Vec<TypedValue>, ordinal: usize) -> Self {
        Self { values, ordinal, payloads: Vec::new() }
    }

    pub(super) fn retained_bytes(&self) -> usize {
        row_bytes(&self.values).saturating_add(self.payloads.capacity().saturating_mul(size_of::<Payload>()))
    }

    pub(super) fn spill(&mut self, file: &mut Spill, keys: &[SortKey]) -> Result<(), Error> {
        let count = self
            .values
            .iter()
            .enumerate()
            .filter(|(slot, value)| eligible(*slot, value, keys))
            .count();
        self.payloads
            .try_reserve_exact(count)
            .map_err(|_| Error::SpillMemory)?;
        for (slot, value) in self.values.iter_mut().enumerate() {
            if !eligible(slot, value, keys) {
                continue;
            }
            let declaration = value.logical_type();
            let bytes = value.as_bytes()?.ok_or(Error::InvalidRow)?;
            let offset = file.append(bytes)?;
            self.payloads.push(Payload {
                slot,
                offset,
                len: bytes.len(),
                declaration,
            });
            // Only entries in payloads are restored. SQL NULL has no spill record.
            *value = TypedValue::NULL;
        }
        Ok(())
    }

    pub(super) fn can_spill(&self, keys: &[SortKey]) -> bool {
        self.values.iter().enumerate().any(|(slot, value)| eligible(slot, value, keys))
    }

    pub(super) fn restore(mut self, file: Option<&mut Spill>) -> Result<Vec<TypedValue>, Error> {
        if self.payloads.is_empty() {
            return Ok(self.values);
        }
        let file = file.ok_or(Error::InvalidRow)?;
        for payload in self.payloads {
            let bytes = file.read(payload.offset, payload.len)?;
            self.values[payload.slot] = TypedValue::bytes(&payload.declaration, bytes.into())?;
        }
        Ok(self.values)
    }
}

fn eligible(slot: usize, value: &TypedValue, keys: &[SortKey]) -> bool {
    matches!(value.view(), ScalarView::Binary(bytes,_) | ScalarView::Text(bytes,..) if bytes.len() > size_of::<Payload>())
        && !keys.iter().any(|key| key.slot.0 == slot)
}

pub(super) struct SpillBudget {
    limit: u64,
    used: Cell<u64>,
}

impl SpillBudget {
    pub(super) fn new(limit: u64) -> Self {
        Self { limit, used: Cell::new(0) }
    }

    fn reserve(&self, bytes: u64) -> Result<(), Error> {
        let used = self.used.get().checked_add(bytes)
            .filter(|used| *used <= self.limit).ok_or(Error::SpillLimit)?;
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
                    let mut spill = Self { file: Some(file), path: Some(path), budget, length: 0 };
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

    fn append(&mut self, bytes: &[u8]) -> Result<u64, Error> {
        let offset = self.length;
        self.budget.reserve(bytes.len() as u64)?;
        self.length += bytes.len() as u64;
        self.file.as_mut().ok_or(Error::InvalidRow)?.write_all(bytes).map_err(io_error)?;
        Ok(offset)
    }

    fn read(&mut self, offset: u64, len: usize) -> Result<Vec<u8>, Error> {
        let mut buffer = Vec::new();
        buffer.try_reserve_exact(len).map_err(|_| Error::SpillMemory)?;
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
    use scalar::{CharacterType,CollationCoercibility,TextType,TextCollation,LobKind};

    #[test]
    fn restore_keeps_declarations_nulls_order_and_arbitrary_bytes() {
        let text = TextType::utf8mb4(TextCollation::Utf8mb4Bin, CollationCoercibility::Implicit);
        let t = LogicalType::varchar(CharacterType {
            max_chars: 512,
            text,
        });
        let b = LogicalType::blob(LobKind::Long);
        let values = vec![
            TypedValue::from_bytes(&t, "世界  ".repeat(24).as_bytes()).unwrap(),
            TypedValue::null(t.clone()),
            TypedValue::from_bytes(&b, &[0, 255].repeat(128)).unwrap(),
            TypedValue::null(b),
        ];
        let mut row = SortRow::new(values.clone(), 73);
        let before = row.retained_bytes();
        let budget = SpillBudget::new(1024);
        let mut file = Spill::create(&budget).unwrap();
        row.spill(&mut file, &[]).unwrap();
        assert!(row.retained_bytes() < before);
        assert_eq!(row.ordinal, 73);
        assert_eq!(row.restore(Some(&mut file)).unwrap(), values);
        drop(file);
        assert_eq!(budget.used.get(), 0);
    }
}
