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

//! Variable-length fields share the owning tablet's MVCC version. An
//! external value carries its chunk payload in that version, so reads,
//! rollbacks and compaction use precisely the same snapshot as the row.
use crate::Error;
use catalog_types::{column_history::StorageStrategy, native_table::VersionedColumns};
use compression::pglz;
use sql_types::{Oid, RowLayout, SqlType};
use values::ScalarValue;

// The prefix is invalid UTF-8. A binary value with the same prefix is
// escaped before writing, including an ADD COLUMN missing value.
const MAGIC: &[u8] = b"\xffTO\0";
const RAW: u8 = 0;
const NATIVE_TEXT: u8 = 4;
const EXTERNAL: u8 = 1;
const COMPRESSED: u8 = 2;
const EXTERNAL_COMPRESSED: u8 = COMPRESSED | EXTERNAL;
const POINTER: usize = 18;
const MAIN_LIMIT: usize = 8160;

pub(crate) fn escape(raw: &[u8]) -> Option<Vec<u8>> {
    raw.starts_with(MAGIC)
        .then(|| [MAGIC, &[RAW], raw].concat())
}

pub(crate) struct Policy {
    strategies: Vec<Option<StorageStrategy>>,
    pub target: usize,
}

impl Policy {
    pub fn new(schema: &VersionedColumns) -> Self {
        let strategies = schema
            .columns
            .iter()
            .filter(|c| c.lifetime.contains(schema.generation))
            .map(|c| {
                let d = &c.definition;
                if d.storage.virtual_only || !d.visible || d.key_position != 0 {
                    return None;
                }
                // Only a PostgreSQL attribute has attstorage. Bootstrap
                // catalog records and native byte fields use raw bytes.
                let strategy = d.storage_strategy?;
                let ty = d.sql_type.as_ref()?.base_type().oid();
                matches!(ty, Oid::TEXT | Oid::VARCHAR | Oid::BPCHAR | Oid::BYTEA)
                    .then_some(strategy)
            })
            .collect::<Vec<_>>();
        let strategies = if strategies.iter().any(Option::is_some) {
            strategies
        } else {
            Vec::new()
        };
        Self {
            strategies,
            target: 2032,
        }
    }

    pub fn heap_bytes(&self) -> usize {
        self.strategies.capacity() * size_of::<Option<StorageStrategy>>()
    }

    pub fn applies(&self, slot: usize) -> bool {
        self.strategies.get(slot).is_some_and(Option::is_some)
    }

    pub fn heap_field(&self, slot: usize, raw: &[u8]) -> Option<(usize, usize)> {
        let mut bytes = raw;
        if self.applies(slot) {
            if let Some(encoded) = raw.strip_prefix(MAGIC) {
                let (&flags, data) = encoded.split_first()?;
                match flags {
                    EXTERNAL | EXTERNAL_COMPRESSED => return Some((POINTER, 1)),
                    COMPRESSED => return Some((data.len() + 4, 4)),
                    RAW | NATIVE_TEXT => bytes = data,
                    _ => return None,
                }
            }
        }
        let plain = self.strategies.get(slot) == Some(&Some(StorageStrategy::Plain));
        Some(if bytes.len() <= 126 && !plain {
            (bytes.len() + 1, 1)
        } else {
            (bytes.len() + 4, 4)
        })
    }

    pub fn pack(
        &self,
        values: &[ScalarValue],
        layout: &RowLayout,
    ) -> Result<Vec<Option<Vec<u8>>>, Error> {
        use StorageStrategy::*;
        let mut size = 24;
        let mut candidates = Vec::new();
        let mut result = Vec::new();
        for (slot, (strategy, value)) in self.strategies.iter().zip(values).enumerate() {
            if value.is_null() {
                continue;
            }
            let Some(strategy) = strategy else {
                let ty = layout
                    .column(slot)
                    .ok_or(Error::InvalidRow)?
                    .sql_type
                    .base_type();
                size += if ty.oid().len_bytes() > 0 {
                    ty.oid().len_bytes() as usize
                } else {
                    value.as_bytes().ok().flatten().map_or(8, |b| b.len() + 4)
                };
                continue;
            };
            let data = value
                .as_bytes()
                .map_err(|_| Error::InvalidRow)?
                .ok_or(Error::InvalidRow)?;
            let width = data.len() + if data.len() <= 126 { 1 } else { 4 };
            size += width;
            if value.is_native_text()
                && layout
                    .column(slot)
                    .ok_or(Error::InvalidRow)?
                    .sql_type
                    .base_type()
                    .oid()
                    == Oid::TEXT
            {
                result.resize_with(values.len(), || None);
                result[slot] = Some([MAGIC, &[NATIVE_TEXT], data].concat());
                continue;
            }
            if let Some(raw) = escape(data) {
                result.resize_with(values.len(), || None);
                result[slot] = Some(raw);
            }
            if *strategy != Plain && width > POINTER {
                candidates.push(Datum {
                    slot,
                    strategy: *strategy,
                    data,
                    width,
                    compressed: None,
                    external: false,
                });
            }
        }
        if size <= self.target || candidates.is_empty() {
            return Ok(result);
        }
        // Try EXTENDED first, then move the largest remaining eligible
        // values out of line. MAIN values may exceed the preferred target.
        for (compress, main) in [(true, false), (false, false), (true, true), (false, true)] {
            let limit = if main && !compress {
                MAIN_LIMIT
            } else {
                self.target
            };
            candidates.sort_by_key(|d| std::cmp::Reverse(d.width));
            for d in &mut candidates {
                if size <= limit {
                    break;
                }
                if d.external || (d.strategy == Main) != main || d.width <= POINTER {
                    continue;
                }
                let old = d.width;
                if compress {
                    if d.strategy == Extended || d.strategy == Main {
                        if let Some(stream) =
                            pglz::compress(d.data).filter(|s| s.len() + 8 < d.width)
                        {
                            d.width = stream.len() + 8;
                            d.compressed = Some(stream);
                        }
                    }
                    if !main && d.width + 24 > limit {
                        d.external = true;
                    }
                } else {
                    d.external = true;
                }
                if d.external {
                    d.width = POINTER;
                }
                size = size - old + d.width;
            }
        }
        result.resize_with(values.len(), || None);
        for d in candidates {
            let mut flags = if d.external { EXTERNAL } else { 0 };
            if d.compressed.is_some() {
                flags |= COMPRESSED;
            }
            if flags == 0 {
                continue;
            }
            let data = d.compressed.as_deref().unwrap_or(d.data);
            let mut out = Vec::with_capacity(MAGIC.len() + 5 + data.len());
            out.extend_from_slice(MAGIC);
            out.push(flags);
            if d.compressed.is_some() {
                out.extend_from_slice(&(d.data.len() as u32).to_le_bytes());
            }
            out.extend_from_slice(data);
            result[d.slot] = Some(out);
        }
        Ok(result)
    }
}

struct Datum<'a> {
    slot: usize,
    strategy: StorageStrategy,
    data: &'a [u8],
    width: usize,
    compressed: Option<Vec<u8>>,
    external: bool,
}

pub(crate) fn external(raw: &[u8]) -> Option<&[u8]> {
    let (&flags, data) = raw.strip_prefix(MAGIC)?.split_first()?;
    (flags & EXTERNAL != 0).then_some(data)
}

pub(crate) fn decode(ty: &SqlType, raw: &[u8], chunk: impl FnOnce() -> Option<std::num::NonZeroU32>) -> Option<ScalarValue> {
    let Some(encoded) = raw.strip_prefix(MAGIC) else {
        return ScalarValue::from_bytes(ty, raw).ok();
    };
    let (&flags, data) = encoded.split_first()?;
    match flags {
        RAW => ScalarValue::from_bytes(ty, data).ok(),
        NATIVE_TEXT if ty.oid() == Oid::TEXT => Some(ScalarValue::native_text(data.into())),
        EXTERNAL => ScalarValue::storage_value(ty, data.into(), data.len(), false, chunk()).ok(),
        COMPRESSED | EXTERNAL_COMPRESSED => {
            let (&length, stream) = data.split_first_chunk::<4>()?;
            let length = u32::from_le_bytes(length) as usize;
            if length > storage_row::MAX_ROW_BYTES {
                return None;
            }
            let decoded = pglz::decompress(stream, length)?;
            let size = data.len() + if flags == COMPRESSED { 4 } else { 0 };
            ScalarValue::storage_value(ty, decoded.into(), size, true, if flags == EXTERNAL_COMPRESSED { chunk() } else { None }).ok()
        }
        _ => None,
    }
}
