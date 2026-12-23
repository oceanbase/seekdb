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

use crate::{key, Error, IndexEncoding, IndexTarget, KeyFormat, RowCodec};
use std::ops::Bound::{Included, Unbounded};
use storage_row::{RowRead, ScanRange};
use values::{Row, ScalarValue};

pub fn scan<'a, R: RowRead>(
    codec: &'a RowCodec,
    read: &'a R,
    first: Option<i64>,
    last: Option<i64>,
) -> Result<RowCursor<'a, R::Rows>, Error> {
    let first = first.map(key);
    let last = last.map(key);
    let lower = first
        .as_ref()
        .map_or(Unbounded, |key| Included(key.as_slice()));
    let upper = last
        .as_ref()
        .map_or(Unbounded, |key| Included(key.as_slice()));
    let rows = read
        .scan(ScanRange {
            lower,
            upper,
            reverse: false,
            limit: usize::MAX,
        })
        .map_err(Error::Engine)?;
    Ok(RowCursor {
        codec,
        rows,
        columns: read.columns(),
    })
}

pub struct RowCursor<'a, I> {
    codec: &'a RowCodec,
    rows: I,
    columns: Option<&'a [u32]>,
}

impl<'a, I: Iterator<Item = error::Result<storage_row::ScannedRow>>> RowCursor<'a, I> {
    pub fn advance(&mut self) -> Result<Option<Row>, Error> {
        Ok(self.advance_keyed()?.map(|(_, row)| row))
    }

    /// Preserve the physical locator, including hidden keys, for locking reads.
    pub fn advance_keyed(&mut self) -> Result<Option<(Vec<u8>, Row)>, Error> {
        let Some((key, row)) = self.rows.next().transpose().map_err(Error::Engine)? else {
            return Ok(None);
        };
        let row = self.codec.decode(&key, &row, self.columns)?;
        Ok(Some((key, row)))
    }
}

/// Both unique (8-byte) and non-unique (16-byte) signed keys use
/// the same order-preserving prefix. Include every locator at the upper bound.
pub fn signed_range<R: RowRead>(read: &R, lower: i64, upper: i64) -> Result<IndexCursor<R::Rows>, Error> {
    let mut end = [u8::MAX; 16];
    end[..8].copy_from_slice(&key(upper));
    let rows = read.scan(ScanRange {
        lower: Included(&key(lower)),
        upper: Included(&end),
        reverse: false,
        limit: usize::MAX,
    }).map_err(Error::Engine)?;
    Ok(IndexCursor { rows, encoding: IndexEncoding::Signed })
}

pub fn lookup<R: RowRead>(
    read: &R,
    encoding: IndexEncoding,
    format: KeyFormat,
    value: &ScalarValue,
) -> Result<IndexCursor<R::Rows>, Error> {
    let range = |lower: &[u8], upper: &[u8]| {
        read.scan(ScanRange {
            lower: Included(lower),
            upper: Included(upper),
            reverse: false,
            limit: usize::MAX,
        })
    };
    // Probe the leading component and leave all predicates in the plan.
    // A packed clustered index carries its locator in the key itself.
    let signed = || value.as_i64().ok().flatten().ok_or(Error::Unsupported);
    let rows = match encoding {
        IndexEncoding::Brin => return Err(Error::Unsupported),
        IndexEncoding::BigEndianPrefix => {
            let n = signed()?;
            let prefix = n.to_be_bytes();
            // Prefixes sort by raw bytes. The successor of ff..ff is
            // unbounded, including when the SQL literal is signed -1.
            let end = (n as u64).checked_add(1).map(u64::to_be_bytes);
            read.scan(ScanRange {
                lower: Included(&prefix),
                upper: end
                    .as_ref()
                    .map_or(Unbounded, |k| std::ops::Bound::Excluded(k.as_slice())),
                reverse: false,
                limit: usize::MAX,
            })
            .map_err(Error::Engine)?
        }
        IndexEncoding::Tuple => {
            let mut prefix = Vec::new();
            row_format::append_key(&mut prefix, value, format)?;
            prefix_range(read, Some(&prefix), Some(prefix.clone()))?
        }
        IndexEncoding::Signed => {let n=signed()?; return signed_range(read,n,n)},
        IndexEncoding::PackedColumn | IndexEncoding::PackedOid => {
            let bits = if encoding == IndexEncoding::PackedOid { 32 } else { 16 };
            let prefix = signed()? << bits;
            range(&key(prefix), &key(prefix | ((1_i64 << bits) - 1))).map_err(Error::Engine)?
        }
        IndexEncoding::NamePrefix => {
            let text = value.as_bytes().ok().flatten().ok_or(Error::Unsupported)?;
            let mut upper = text.to_vec();
            while upper.last() == Some(&b' ') {
                upper.pop();
            }
            upper.push(0xff);
            range(&upper[..upper.len() - 1], &upper).map_err(Error::Engine)?
        }
    };
    Ok(IndexCursor { rows, encoding })
}

pub struct IndexCursor<I> {
    rows: I,
    encoding: IndexEncoding,
}

impl<I: Iterator<Item = error::Result<storage_row::ScannedRow>>> Iterator for IndexCursor<I> {
    type Item = Result<i64, Error>;

    fn next(&mut self) -> Option<Self::Item> {
        self.rows.next().map(|row| {
            let (key, row) = row.map_err(Error::Engine)?;
            let locator: &[u8] = if matches!(self.encoding, IndexEncoding::PackedColumn | IndexEncoding::PackedOid) {
                key.as_ref()
            } else if self.encoding == IndexEncoding::Tuple {
                row.as_ref().get(..8).ok_or(Error::InvalidRow)?
            } else {
                row.as_ref()
            };
            let primary = u64::from_be_bytes(locator.try_into().map_err(|_| Error::InvalidRow)?);
            Ok((primary ^ (1 << 63)) as i64)
        })
    }
}

/// Inclusive prefix bounds include all trailing components and locators.
pub fn tuple_range<R: RowRead>(
    read: &R,
    target: &IndexTarget,
    lower: Option<&[ScalarValue]>,
    upper: Option<&[ScalarValue]>,
) -> Result<R::Rows, Error> {
    let prefix = |values: &[ScalarValue]| -> Result<Vec<u8>, Error> {
        let mut bytes = Vec::new();
        for (position, value) in values.iter().enumerate() {
            let format = target.key_format(position).ok_or(Error::InvalidRow)?;
            row_format::append_key(&mut bytes, value, format)?;
        }
        Ok(bytes)
    };
    let start = lower.map(prefix).transpose()?;
    prefix_range(read, start.as_deref(), upper.map(prefix).transpose()?)
}

fn prefix_range<R: RowRead>(
    read: &R,
    start: Option<&[u8]>,
    mut end: Option<Vec<u8>>,
) -> Result<R::Rows, Error> {
    if let Some(bytes) = &mut end {
        while bytes.last() == Some(&255) { bytes.pop(); }
        *bytes.last_mut().ok_or(Error::InvalidRow)? += 1;
    }
    read.scan(ScanRange {
        lower: start.map_or(Unbounded, Included),
        upper: end.as_deref().map_or(Unbounded, std::ops::Bound::Excluded),
        reverse: false,
        limit: usize::MAX,
    }).map_err(Error::Engine)
}

/// Group hits by signed locator block so base rows are visited once, in
/// physical order, regardless of the order of secondary key components.
#[derive(Default)]
pub struct LocatorBitmap(std::collections::BTreeMap<i64, u64>);

impl LocatorBitmap {
    pub fn insert(&mut self, payload: &[u8]) -> Result<(), Error> {
        let bytes = payload.first_chunk::<8>().ok_or(Error::InvalidRow)?;
        let id = (u64::from_be_bytes(*bytes) ^ (1 << 63)) as i64;
        *self.0.entry(id >> 6).or_default() |= 1 << (id & 63);
        Ok(())
    }

    pub fn locators(self) -> impl Iterator<Item = i64> {
        self.0.into_iter().flat_map(|(block, mut bits)| {
            std::iter::from_fn(move || {
                if bits == 0 { return None; }
                let bit = bits.trailing_zeros();
                bits &= bits - 1;
                Some((block << 6) | i64::from(bit))
            })
        })
    }
}
