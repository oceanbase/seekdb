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
use engine::{ScanRange, TabletRead, TabletScan};
use std::ops::Bound::{Included, Unbounded};
use values::{Row, ScalarValue, ScalarValueView};

impl RowCodec {
    pub fn require_non_null(&self, read: &TabletRead, column: u64) -> Result<(), Error> {
        let slot = self
            .columns()
            .iter()
            .position(|c| c.id == column)
            .ok_or(Error::InvalidRow)?;
        let mut rows = self.scan(read, None, None)?;
        while let Some(row) = rows.advance()? {
            if row.values()[slot].is_null() {
                return Err(Error::NotNullViolation);
            }
        }
        Ok(())
    }

    pub fn projection(&self, slots: &[usize]) -> Result<Option<Vec<u32>>, Error> {
        if self.reads_all_values(slots) {
            return Ok(None);
        }
        let ids = slots
            .iter()
            .filter(|&&slot| slot != self.primary_slot())
            .map(|&slot| {
                u32::try_from(self.columns().get(slot).ok_or(Error::InvalidRow)?.id)
                    .map_err(|_| Error::InvalidRow)
            })
            .collect::<Result<_, _>>()?;
        Ok(Some(ids))
    }

    pub fn scan<'a>(
        &'a self,
        read: &'a TabletRead,
        first: Option<i64>,
        last: Option<i64>,
    ) -> Result<RowCursor<'a>, Error> {
        let first = first.map(key);
        let last = last.map(key);
        let lower = first
            .as_ref()
            .map_or(Unbounded, |key| Included(key.as_slice()));
        let upper = last
            .as_ref()
            .map_or(Unbounded, |key| Included(key.as_slice()));
        let rows = read.scan(ScanRange {
            lower,
            upper,
            reverse: false,
            limit: usize::MAX,
        })?;
        Ok(RowCursor {
            codec: self,
            rows,
            columns: read.columns(),
        })
    }
}

pub struct RowCursor<'a> {
    codec: &'a RowCodec,
    rows: TabletScan,
    columns: Option<&'a [u32]>,
}

impl<'a> RowCursor<'a> {
    /// Decode directly while the scan still owns the current storage image.
    pub fn advance_into(
        &mut self,
        output: &mut values::DataChunkWriter,
        row_index: usize,
    ) -> Result<bool, Error> {
        let Some((key, row)) = self.rows.next().transpose()? else {
            return Ok(false);
        };
        self.codec
            .decode_into(&key, &row.value, self.columns, output, row_index)?;
        Ok(true)
    }

    pub fn advance(&mut self) -> Result<Option<Row>, Error> {
        let Some((key, row)) = self.rows.next().transpose()? else {
            return Ok(None);
        };
        self.codec.decode(&key, &row.value, self.columns).map(Some)
    }
}

pub fn lookup(
    read: &TabletRead,
    encoding: IndexEncoding,
    value: &ScalarValue,
) -> Result<impl Iterator<Item = Result<i64, Error>>, Error> {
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
    let rows = match (encoding, value.view()) {
        (IndexEncoding::BigEndianPrefix, ScalarValueView::Signed { value: n, .. }) => {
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
            })?
        }
        (IndexEncoding::Signed, ScalarValueView::Signed { value: n, .. }) => {
            let prefix = key(n);
            let mut upper = [u8::MAX; 16];
            upper[..8].copy_from_slice(&prefix);
            range(&prefix, &upper)?
        }
        (IndexEncoding::PackedColumn, ScalarValueView::Signed { value: n, .. }) => {
            let prefix = n << 16;
            range(&key(prefix), &key(prefix | 0xffff))?
        }
        (IndexEncoding::NamePrefix, ScalarValueView::Text { bytes: text, .. }) => {
            let mut upper = text.to_vec();
            while upper.last() == Some(&b' ') {
                upper.pop();
            }
            upper.push(0xff);
            range(&upper[..upper.len() - 1], &upper)?
        }
        _ => return Err(Error::Unsupported),
    };
    Ok(rows.map(move |row| {
        let (key, row) = row?;
        let locator: &[u8] = if encoding == IndexEncoding::PackedColumn {
            key.as_ref()
        } else {
            row.value.as_ref()
        };
        let primary = u64::from_be_bytes(locator.try_into().map_err(|_| Error::InvalidRow)?);
        Ok((primary ^ (1 << 63)) as i64)
    }))
}
