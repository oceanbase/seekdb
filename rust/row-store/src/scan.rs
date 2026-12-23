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
    scan_projected(codec, read, read.columns(), first, last)
}

/// A worker-local read may be dropped once it has opened its owned iterator.
/// The pinned read's matching column list remains valid until the scan ends.
pub fn scan_projected<'a, R: RowRead>(
    codec: &'a RowCodec, read: &R, columns: Option<&'a [u32]>,
    first: Option<i64>, last: Option<i64>,
) -> Result<RowCursor<'a, R::Rows>, Error> {
    let first = first.map(key);
    let last = last.map(key);
    let lower = first
        .as_ref()
        .map_or(Unbounded, |key| Included(key.as_slice()));
    let upper = last
        .as_ref()
        .map_or(Unbounded, |key| Included(key.as_slice()));
    scan_bytes(codec, read, columns, lower, upper)
}

/// Encoded bounds are consumed when opening the iterator. They can borrow
/// an index posting or a temporary key without outliving the scan.
pub fn scan_bytes<'a, R: RowRead>(
    codec: &'a RowCodec, read: &R, columns: Option<&'a [u32]>,
    lower: std::ops::Bound<&[u8]>, upper: std::ops::Bound<&[u8]>,
) -> Result<RowCursor<'a, R::Rows>, Error> {
    scan_physical(codec, read, columns, ScanRange { lower, upper, reverse: false, limit: usize::MAX })
}

pub fn scan_physical<'a, R: RowRead>(
    codec: &'a RowCodec, read: &R, columns: Option<&'a [u32]>, range: ScanRange<'_>,
) -> Result<RowCursor<'a, R::Rows>, Error> {
    let rows = read.scan(range).map_err(Error::Engine)?;
    Ok(RowCursor {
        codec,
        rows,
        columns,
    })
}

pub struct RowCursor<'a, I> {
    codec: &'a RowCodec,
    rows: I,
    columns: Option<&'a [u32]>,
}

impl<'a, I: Iterator<Item = error::Result<storage_row::ScannedRow>>> RowCursor<'a, I> {
    pub fn advance(&mut self) -> Result<Option<Row>, Error> {
        Ok(self.advance_with_writer()?.map(|(row, _)| row))
    }

    pub fn advance_with_writer(&mut self) -> Result<Option<(Row, Option<u32>)>, Error> {
        let Some((key, row)) = self.rows.next().transpose().map_err(Error::Engine)? else {
            return Ok(None);
        };
        self.codec.decode_with_writer(&key, &row, self.columns).map(Some)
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

/// Non-unique signed keys place NULLs after the last signed key. Assign
/// those entries to the final worker, including when the table is all NULL.
pub fn signed_partition<R: RowRead>(read: &R, lower: i64, upper: i64) -> Result<R::Rows, Error> {
    let mut end = [u8::MAX; 16];
    end[..8].copy_from_slice(&key(upper));
    read.scan(ScanRange {
        lower: Included(&key(lower)),
        upper: if upper == i64::MAX { Unbounded } else { Included(&end) },
        reverse: false,
        limit: usize::MAX,
    }).map_err(Error::Engine)
}

/// Fetch a single ordered index member without visiting the heap. The
/// signed encoding stores NULL beyond all 16-byte key/locator pairs. Tuple
/// columns instead start with a marker (0 for values, 1 for NULL).
pub fn signed_endpoint<R: RowRead>(
    read: &R, encoding: IndexEncoding, prefix: &[i64], lower: i64, upper: i64, reverse: bool,
    order: row_format::KeyOrder,
) -> Result<Option<i64>, Error> {
    use std::ops::Bound::Excluded;
    if lower > upper { return Ok(None); }
    let mut start = Vec::new();
    match encoding {
        IndexEncoding::Signed if prefix.is_empty() => {}
        IndexEncoding::Tuple => {
            for &n in prefix { row_format::append_key(&mut start, &ScalarValue::bigint(n))?; }
            start.push(u8::from(order.nulls_first));
        }
        _ => return Err(Error::InvalidRow),
    }
    // DESC complements the value bytes, independently of the NULL
    // marker. Complementing a signed integer commutes with sign-bit bias.
    let (lower, upper) = if order.descending { (!upper, !lower) } else { (lower, upper) };
    let reverse = reverse ^ order.descending;
    let offset = start.len();
    let mut end = start.clone();
    start.extend_from_slice(&key(lower));
    end.extend_from_slice(&key(upper));
    let upper = if encoding == IndexEncoding::Signed {
        end.extend_from_slice(&[255; 8]);
        Included(end.as_slice())
    } else {
        // Exclude the successor of this component, including all suffixes
        // of the last qualifying key even at INT64_MAX.
        while end.last() == Some(&255) { end.pop(); }
        *end.last_mut().ok_or(Error::InvalidRow)? += 1;
        Excluded(end.as_slice())
    };
    let mut rows = read.scan(ScanRange { lower: Included(&start), upper, reverse, limit: 1 })
        .map_err(Error::Engine)?;
    let Some(item) = rows.next() else { return Ok(None) };
    let (bytes, _) = item.map_err(Error::Engine)?;
    let n = LocatorBitmap::locator(bytes.get(offset..).ok_or(Error::InvalidRow)?)?;
    Ok(Some(if order.descending { !n } else { n }))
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
        IndexEncoding::ExclusionOps(_) | IndexEncoding::IntArray | IndexEncoding::TextPrefix | IndexEncoding::TextRange
        | IndexEncoding::RecordHash | IndexEncoding::RecordArray | IndexEncoding::JsonbOps | IndexEncoding::JsonbPath | IndexEncoding::Trigram => return Err(Error::Unsupported),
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
            format.append(&mut prefix, value)?;
            prefix_range(read, Some(&prefix), Some(prefix.clone()), true)?
        }
        IndexEncoding::ScalarHash => {
            let hash = row_format::scalar_hash(value).map_err(|_| Error::Unsupported)?.ok_or(Error::Unsupported)?;
            let prefix = key(hash);
            prefix_range(read, Some(&prefix), Some(prefix.to_vec()), true)?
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

impl<I: Iterator<Item = error::Result<storage_row::ScannedRow>>> IndexCursor<I> {
    pub fn locators(self, codec: &RowCodec) -> impl Iterator<Item = Result<crate::RowKey, Error>> + use<'_, I> {
        self.rows.map(move |entry| {
            let (key, payload) = entry.map_err(Error::Engine)?;
            if matches!(self.encoding, IndexEncoding::PackedColumn | IndexEncoding::PackedOid) {
                return Ok(crate::RowKey::from_vec(key));
            }
            Ok(crate::RowKey::from_slice(codec.index_locator(&key, &payload)?))
        })
    }

    /// The signed covering paths reconstruct a single compact primary column.
    pub fn signed(self) -> impl Iterator<Item = Result<i64, Error>> {
        self.rows.map(|entry| {
            let (key, payload) = entry.map_err(Error::Engine)?;
            RowCodec::signed_index_locator(&key, &payload)
        })
    }
}

/// A clustered two-column catalog key stores the OID in the high
/// bits and the complete signed attribute number in the low 16 bits.
pub fn packed_column<R: RowRead>(read: &R, values: &[ScalarValue]) -> Result<IndexCursor<R::Rows>, Error> {
    let [rel, number] = values else {return Err(Error::InvalidRow)};
    let integer = |v: &ScalarValue| v.as_i64().ok().flatten().ok_or(Error::InvalidRow);
    let oid = u32::try_from(integer(rel)?).map_err(|_| Error::InvalidRow)?;
    let number = i16::try_from(integer(number)?).map_err(|_| Error::InvalidRow)?;
    let bytes = key((i64::from(oid) << 16) | i64::from(number as u16));
    let rows = read.scan(ScanRange {
        lower: Included(&bytes), upper: Included(&bytes), reverse: false, limit: 1,
    }).map_err(Error::Engine)?;
    Ok(IndexCursor {rows, encoding:IndexEncoding::PackedColumn})
}

/// Catalog names sort by UTF-8 bytes. In a composite index the name
/// ends with a zero byte, followed by the remaining key components.
pub fn name_range<R: RowRead>(read: &R, bounds: &[ScalarValue]) -> Result<R::Rows, Error> {
    let bytes = |v: &ScalarValue| v.as_bytes().ok().flatten().map(<[u8]>::to_vec).ok_or(Error::InvalidRow);
    let (start, end) = match bounds {
        [name] => {
            let start = bytes(name)?;
            let mut end = start.clone();
            end.push(1);
            (start, end)
        }
        [lo, hi] => (bytes(lo)?, bytes(hi)?),
        _ => return Err(Error::InvalidRow),
    };
    read.scan(ScanRange {
        lower: Included(&start),
        upper: std::ops::Bound::Excluded(&end),
        reverse: false,
        limit: usize::MAX,
    }).map_err(Error::Engine)
}

/// Inclusive prefix bounds include all trailing components and locators.
pub fn tuple_range<R: RowRead>(
    read: &R,
    target: &IndexTarget,
    lower: Option<&[ScalarValue]>,
    upper: Option<&[ScalarValue]>,
) -> Result<R::Rows, Error> {
    scan_prefixes(read, target, lower, upper, true)
}

/// Stream all visible entries in descending physical key order.
pub fn index_backward<R: RowRead>(read: &R) -> Result<R::Rows, Error> {
    read.scan(ScanRange {
        lower: Unbounded,
        upper: Unbounded,
        reverse: true,
        limit: usize::MAX,
    }).map_err(Error::Engine)
}

/// Stop before all entries whose leading components match the upper bound.
pub fn tuple_before<R: RowRead>(read: &R, target: &IndexTarget, upper: &[ScalarValue]) -> Result<R::Rows, Error> {
    scan_prefixes(read, target, None, Some(upper), false)
}

fn scan_prefixes<R: RowRead>(
    read: &R,
    target: &IndexTarget,
    lower: Option<&[ScalarValue]>,
    upper: Option<&[ScalarValue]>,
    inclusive: bool,
) -> Result<R::Rows, Error> {
    let prefix = |values: &[ScalarValue]| -> Result<Vec<u8>, Error> {
        let mut bytes = Vec::new();
        for (position, value) in values.iter().enumerate() {
            target.key_format(position).append(&mut bytes, value)?;
        }
        Ok(bytes)
    };
    let start = lower.map(prefix).transpose()?;
    prefix_range(read, start.as_deref(), upper.map(prefix).transpose()?, inclusive)
}

/// Exclusive upper bound for every byte string starting with this prefix.
/// An empty or all-FF prefix has no finite successor.
pub fn prefix_end(mut bytes: Vec<u8>) -> Option<Vec<u8>> {
    while bytes.last() == Some(&255) { bytes.pop(); }
    *bytes.last_mut()? += 1;
    Some(bytes)
}

fn prefix_range<R: RowRead>(
    read: &R,
    start: Option<&[u8]>,
    mut end: Option<Vec<u8>>,
    inclusive: bool,
) -> Result<R::Rows, Error> {
    if inclusive { end = end.and_then(prefix_end); }
    read.scan(ScanRange {
        lower: start.map_or(Unbounded, Included),
        upper: end.as_deref().map_or(Unbounded, std::ops::Bound::Excluded),
        reverse: false,
        limit: usize::MAX,
    }).map_err(Error::Engine)
}

/// Reduce each block's sorted, snapshot-visible entries to its minimum and
/// maximum. The bitmap includes all members of overlapping blocks, so the
/// original predicate must be rechecked on the heap.
pub fn range_bitmap(
    rows: impl Iterator<Item = error::Result<storage_row::ScannedRow>>,
    value: &ScalarValue,
    check: &mut dyn FnMut() -> error::Result<()>,
) -> error::Result<LocatorBitmap> {
    let mut bound = Vec::new();
    row_format::append_key(&mut bound, value)?;
    let mut bitmap = LocatorBitmap::default();
    let mut pending = None;
    let mut bits = 0;
    let mut overlaps = false;
    let mut started = false;
    for row in rows {
        check()?;
        let (key, payload) = row?;
        let prefix = key.first_chunk::<8>().ok_or(Error::InvalidRow)?;
        let id = RowCodec::signed_index_locator(&key, &payload)?;
        let locator = (id ^ i64::MIN) as u64;
        let block = id >> 6;
        if locator >> 6 != u64::from_be_bytes(*prefix) || key.len() < 17 {
            return Err(Error::InvalidRow.into());
        }
        let member = &key[8..key.len() - 8];
        if pending != Some(block) {
            if let (true, Some(old)) = (overlaps, pending) {
                bitmap.0.insert(old, bits);
            }
            pending = Some(block);
            bits = 0;
            started = member <= bound.as_slice();
            overlaps = false;
        }
        bits |= 1u64 << (id & 63);
        overlaps |= started && member >= bound.as_slice();
    }
    if let (true, Some(last)) = (overlaps, pending) {
        bitmap.0.insert(last, bits);
    }
    Ok(bitmap)
}

/// Group hits by signed locator block so base rows are visited once, in
/// physical order, regardless of the order of secondary key components.
#[derive(Default)]
pub struct LocatorBitmap(std::collections::BTreeMap<i64, u64>, std::collections::BTreeSet<crate::RowKey>);

impl LocatorBitmap {
    pub fn locator(payload: &[u8]) -> Result<i64, Error> {
        let bytes = payload.first_chunk::<8>().ok_or(Error::InvalidRow)?;
        row_format::decode_signed(bytes)
    }

    pub fn insert(&mut self, payload: &[u8]) -> Result<(), Error> {
        self.insert_id(Self::locator(payload)?);
        Ok(())
    }

    pub fn insert_id(&mut self, id: i64) {
        *self.0.entry(id >> 6).or_default() |= 1 << (id & 63);
    }

    pub fn intersect(&mut self, other: &Self) {
        self.1.retain(|key| other.1.contains(key));
        self.0.retain(|block, bits| {
            *bits &= other.0.get(block).copied().unwrap_or_default();
            *bits != 0
        });
    }

    /// Number of distinct heap locators, before consuming the bitmap.
    pub fn cardinality(&self) -> u64 {
        self.0.values().map(|bits| u64::from(bits.count_ones())).sum::<u64>() + self.1.len() as u64
    }

    pub fn insert_entry(&mut self, codec: &RowCodec, (key, payload): storage_row::ScannedRow) -> Result<(), Error> {
        let locator = codec.index_locator(&key, &payload)?;
        if codec.compact_primary() {
            self.insert(locator)?;
        } else {
            self.1.insert(crate::RowKey::from_slice(locator));
        }
        Ok(())
    }

    pub fn keys(mut self) -> impl Iterator<Item = crate::RowKey> {
        let wide = std::mem::take(&mut self.1);
        self.locators().map(|id| crate::RowKey::from_slice(&key(id))).chain(wide)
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
