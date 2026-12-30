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

//! Fixed-width NULL and signed payloads for both sequential replay and sort runs.

use super::{Error, ScalarValue, Spill, SpillBudget};

pub(super) const FIELD_BYTES: usize = 1 + size_of::<i64>();
const BLOCK_BYTES: usize = FIELD_BYTES * 256;

pub(super) fn decode(field: &[u8; FIELD_BYTES]) -> Option<i64> {
    (field[0] != 0).then(|| i64::from_ne_bytes(field[1..].try_into().unwrap()))
}

pub(super) struct SignedBlock {
    bytes: [u8; BLOCK_BYTES],
    used: usize,
}

impl SignedBlock {
    pub(super) fn new() -> Self {
        Self {
            bytes: [0; BLOCK_BYTES],
            used: 0,
        }
    }

    pub(super) fn push(&mut self, file: &mut Spill, value: Option<i64>) -> Result<(), Error> {
        if self.used == BLOCK_BYTES {
            self.flush(file)?;
        }
        self.bytes[self.used] = u8::from(value.is_some());
        self.bytes[self.used + 1..self.used + FIELD_BYTES]
            .copy_from_slice(&value.unwrap_or_default().to_ne_bytes());
        self.used += FIELD_BYTES;
        Ok(())
    }

    pub(super) fn flush(&mut self, file: &mut Spill) -> Result<(), Error> {
        file.append(&self.bytes[..self.used])?;
        self.used = 0;
        Ok(())
    }
}

/// Append one or more batches, then replay once in input order. No row
/// offsets or sort keys need to remain resident between batches.
pub(crate) struct SignedSpool {
    file: Spill,
    width: usize,
    offset: u64,
}

impl SignedSpool {
    pub(crate) fn new(budget: &SpillBudget, width: usize) -> Result<Self, Error> {
        Ok(Self {
            file: Spill::create(budget)?,
            width,
            offset: 0,
        })
    }

    pub(crate) fn bytes(&self) -> u64 {
        self.file.length
    }

    pub(crate) fn exhausted(&self) -> bool {
        self.offset == self.file.length
    }

    pub(crate) fn write<E: From<Error>>(
        &mut self,
        rows: Vec<Vec<ScalarValue>>,
        check: &dyn Fn() -> Result<(), E>,
    ) -> Result<(), E> {
        let mut block = SignedBlock::new();
        for row in rows {
            check()?;
            if row.len() != self.width {
                return Err(Error::InvalidRow.into());
            }
            for value in row {
                block.push(&mut self.file, value.as_i64().map_err(Error::from)?)?;
            }
        }
        block.flush(&mut self.file)?;
        Ok(())
    }

    pub(crate) fn read(&mut self, max: usize) -> Result<Vec<Vec<ScalarValue>>, Error> {
        let remaining = (self.file.length - self.offset) / (self.width * FIELD_BYTES) as u64;
        let count = remaining.min(max as u64) as usize;
        let mut rows = Vec::with_capacity(count);
        let mut buffer = [0; BLOCK_BYTES];
        let mut unread = count * self.width * FIELD_BYTES;
        let mut row = Vec::new();
        while unread != 0 {
            let length = unread.min(buffer.len());
            self.file.read_into(self.offset, &mut buffer[..length])?;
            self.offset += length as u64;
            unread -= length;
            for field in buffer[..length].as_chunks::<FIELD_BYTES>().0 {
                if row.is_empty() {
                    row.reserve_exact(self.width);
                }
                row.push(decode(field).map_or(ScalarValue::NULL, ScalarValue::bigint));
                if row.len() == self.width {
                    rows.push(std::mem::take(&mut row));
                }
            }
        }
        Ok(rows)
    }
}
