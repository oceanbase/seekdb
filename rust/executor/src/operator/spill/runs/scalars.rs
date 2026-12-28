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

//! Run fields for a layout containing signed integers and text. Every field
//! has the same nine-byte header, followed by the original bytes for text.
//! The SQL declaration stays in the plan. Storage metadata belongs to the
//! individual value and can be observed after sorting (e.g. pg_column_size).

use super::{Error, Reader, SortRow, Spill, BLOCK_BYTES, FIELD_BYTES};
use sql_types::Oid;
use std::sync::Arc;
use values::ScalarValue;

const NULL: u8 = 0;
const SIGNED: u8 = 1;
const TEXT: u8 = 2;
const NATIVE: u8 = 3;
const STORED: u8 = 4;
const COMPRESSED: u8 = 5;

#[derive(Clone, Copy, Default)]
pub(super) struct HeadSizes {
    pub(super) largest: usize,
    pub(super) second: usize,
    pub(super) total: usize,
}

/// Measure the first pass before streaming it. Merging preserves the
/// encoded size, so each subsequent run just adds the input lengths.
pub(super) fn measure<E: From<Error>>(
    rows: &[SortRow],
    heads: &mut HeadSizes,
    check: &dyn Fn() -> Result<(), E>,
) -> Result<u64, E> {
    let mut length = 0u64;
    for (index, row) in rows.iter().enumerate() {
        if index.is_multiple_of(1024) {
            check()?;
        }
        let size = row.retained_bytes();
        heads.total = heads.total.saturating_add(size);
        heads.second = heads.second.max(size.min(heads.largest));
        heads.largest = heads.largest.max(size);
        for value in row.values()? {
            let bytes = value.as_bytes().ok().flatten().map_or(0, <[u8]>::len);
            length = length
                .checked_add(FIELD_BYTES as u64)
                .and_then(|n| n.checked_add(bytes as u64))
                .ok_or(Error::SpillLimit)?;
        }
    }
    Ok(length)
}

pub(super) struct Block {
    buffer: [u8; BLOCK_BYTES],
    used: usize,
}

impl Block {
    pub(super) fn new() -> Self {
        Self {
            buffer: [0; BLOCK_BYTES],
            used: 0,
        }
    }

    pub(super) fn flush(&mut self, file: &mut Spill) -> Result<(), Error> {
        if self.used != 0 {
            file.append(&self.buffer[..self.used])?;
            self.used = 0;
        }
        Ok(())
    }

    fn append(&mut self, file: &mut Spill, bytes: &[u8]) -> Result<(), Error> {
        if bytes.len() > BLOCK_BYTES - self.used {
            self.flush(file)?;
            if bytes.len() >= BLOCK_BYTES {
                return file.append(bytes);
            }
        }
        self.buffer[self.used..self.used + bytes.len()].copy_from_slice(bytes);
        self.used += bytes.len();
        Ok(())
    }

    pub(super) fn push(&mut self, file: &mut Spill, row: &SortRow) -> Result<(), Error> {
        for value in row.values()? {
            let mut header = [NULL; FIELD_BYTES];
            let mut payload = &[][..];
            if let Ok(integer) = value.as_i64() {
                if let Some(integer) = integer {
                    header[0] = SIGNED;
                    header[1..].copy_from_slice(&integer.to_ne_bytes());
                }
            } else {
                payload = value.as_bytes()?.ok_or(Error::InvalidRow)?;
                let length = u32::try_from(payload.len()).map_err(|_| Error::SpillLimit)?;
                header[1..5].copy_from_slice(&length.to_ne_bytes());
                header[0] = if let Some(size) = value.stored_size() {
                    let size = u32::try_from(size).map_err(|_| Error::InvalidRow)?;
                    header[5..].copy_from_slice(&size.to_ne_bytes());
                    if value.is_pglz() {
                        COMPRESSED
                    } else {
                        STORED
                    }
                } else if value.is_native_text() {
                    NATIVE
                } else {
                    TEXT
                };
            }
            self.append(file, &header)?;
            self.append(file, payload)?;
        }
        Ok(())
    }
}

impl Reader {
    fn read_exact(&mut self, file: &mut Spill, mut out: &mut [u8]) -> Result<(), Error> {
        while !out.is_empty() {
            // Do not route a large field through many small reader blocks.
            if self.position == self.block.len() && out.len() >= self.block.len() {
                if out.len() as u64 > self.end - self.offset {
                    return Err(Error::InvalidRow);
                }
                file.read_into(self.offset, out)?;
                self.offset += out.len() as u64;
                break;
            }
            if !self.fill(file)? {
                return Err(Error::InvalidRow);
            }
            let count = out.len().min(self.block.len() - self.position);
            out[..count].copy_from_slice(&self.block[self.position..self.position + count]);
            self.position += count;
            out = &mut out[count..];
        }
        Ok(())
    }

    pub(super) fn read_scalars(
        &mut self,
        file: &mut Spill,
        width: usize,
        ordinal: usize,
        max_head: usize,
    ) -> Result<SortRow, Error> {
        let mut values = Vec::new();
        values
            .try_reserve_exact(width)
            .map_err(|_| Error::SpillMemory)?;
        // Even inline text fits in its ScalarValue slot. Bound both individual
        // allocations and the sum of field lengths by the original row charge.
        let mut remaining = max_head;
        for _ in 0..width {
            let mut field = [0; FIELD_BYTES];
            self.read_exact(file, &mut field)?;
            let value = match field[0] {
                NULL => ScalarValue::NULL,
                SIGNED => ScalarValue::bigint(i64::from_ne_bytes(field[1..].try_into().unwrap())),
                TEXT | NATIVE | STORED | COMPRESSED => {
                    let length = u32::from_ne_bytes(field[1..5].try_into().unwrap()) as usize;
                    remaining = remaining.checked_sub(length).ok_or(Error::InvalidRow)?;
                    let available = self.block.len() - self.position;
                    let declaration = Oid::TEXT.sql_type();
                    let bytes = if length <= available {
                        self.position += length;
                        let bytes = &self.block[self.position - length..self.position];
                        if field[0] == TEXT {
                            values.push(ScalarValue::from_bytes(&declaration, bytes)?);
                            continue;
                        }
                        Arc::from(bytes)
                    } else {
                        if (length - available) as u64 > self.end - self.offset {
                            return Err(Error::InvalidRow);
                        }
                        // Collecting an exact-length repeat allocates the final Arc
                        // directly. Fill it before sharing, even for very large fields.
                        let mut bytes: Arc<[u8]> = std::iter::repeat_n(0, length).collect();
                        self.read_exact(file, Arc::get_mut(&mut bytes).ok_or(Error::InvalidRow)?)?;
                        bytes
                    };
                    match field[0] {
                        TEXT => ScalarValue::bytes(&declaration, bytes)?,
                        NATIVE => ScalarValue::native_text(bytes),
                        _ => {
                            let size = u32::from_ne_bytes(field[5..].try_into().unwrap()) as usize;
                            ScalarValue::stored_bytes(
                                &declaration,
                                bytes,
                                size,
                                field[0] == COMPRESSED,
                            )?
                        }
                    }
                }
                _ => return Err(Error::InvalidRow),
            };
            values.push(value);
        }
        SortRow::new(values, ordinal, false)
    }
}
