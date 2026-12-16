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

use crate::{key, Error, IndexEncoding, RowCodec};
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
        let Some((key, row)) = self.rows.next().transpose().map_err(Error::Engine)? else {
            return Ok(None);
        };
        self.codec.decode(&key, &row, self.columns).map(Some)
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
            row_format::append_key(&mut prefix, value)?;
            let mut end = prefix.clone();
            while end.last() == Some(&255) {
                end.pop();
            }
            let last = end.last_mut().ok_or(Error::InvalidRow)?;
            *last += 1;
            read.scan(ScanRange {
                lower: Included(&prefix),
                upper: std::ops::Bound::Excluded(&end),
                reverse: false,
                limit: usize::MAX,
            }).map_err(Error::Engine)?
        }
        IndexEncoding::Signed => {let n=signed()?; return signed_range(read,n,n)},
        IndexEncoding::PackedColumn => {let n=signed()?;
            let prefix = n << 16;
            range(&key(prefix), &key(prefix | 0xffff)).map_err(Error::Engine)?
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
            let locator: &[u8] = if self.encoding == IndexEncoding::PackedColumn {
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
