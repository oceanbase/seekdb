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
use storage_row::{RowRead, RowScan, ScanRange};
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

impl<I: RowScan> RowCursor<'_, I> {
    pub fn advance(&mut self) -> Result<Option<Row>, Error> {
        Ok(self.advance_with_writer()?.map(|(row, _)| row))
    }

    /// Merge an ascending stream of known-visible locators with this scan.
    /// Skip gaps before SQL decoding, checking cancellation even in long gaps.
    fn advance_to(
        &mut self, target: &[u8], check: &mut dyn FnMut() -> error::Result<()>,
    ) -> Result<(Row, Option<u32>), Error> {
        loop {
            check().map_err(Error::Engine)?;
            let row = self.rows.next_for_decode(|key, value| match key.cmp(target) {
                std::cmp::Ordering::Less => None,
                std::cmp::Ordering::Equal => Some(self.codec.decode_with_writer(key, value, self.columns)),
                std::cmp::Ordering::Greater => Some(Err(Error::InvalidRow)),
            }).map_err(Error::Engine)?.ok_or(Error::InvalidRow)?;
            if let Some(row) = row {
                return row;
            }
        }
    }

    /// A fixed projection overwrites the same slots on every pull. Keep
    /// other slots NULL even when the visitor takes ownership of values.
    pub fn visit_batch<E: From<Error>>(
        &mut self, limit: usize, borrow: Option<values::JsonFields<usize>>, mut check: impl FnMut() -> Result<(), E>,
        mut visit: impl FnMut(values::BatchRow<'_>) -> Result<bool, E>,
    ) -> Result<usize, E> {
        let mut image = None;
        let fields = borrow.and_then(|slots| self.codec.json_projection(self.columns, slots));
        let new_row = || vec![ScalarValue::NULL; self.codec.layout().len()];
        let mut values = if fields.is_some() { Vec::new() } else { new_row() };
        for index in 0..limit {
            check()?;
            if image.is_some() {
                // Drop any scalar's slice of the last overflow row before refill.
                values.fill(ScalarValue::NULL);
            }
            let next = self.rows.decode_with_buffer(&mut image, |key, row| {
                if let Some(fields) = fields {
                    if let Some(data) = self.codec.borrowed_json(key, row, self.columns, fields)? {
                        if visit(values::BatchRow::Json(data))? { return Ok::<_, E>(()); }
                    }
                    // Materialize the batch buffer on the first fallback.
                    if values.is_empty() { values = new_row(); }
                }
                self.codec.decode_into(key, row, self.columns, &mut values)?;
                visit(values::BatchRow::Decoded(&mut values))?;
                Ok(())
            }).map_err(Error::Engine)?;
            let Some(_) = next.transpose()? else { return Ok(index) };
        }
        Ok(limit)
    }

    pub fn advance_with_writer(&mut self) -> Result<Option<(Row, Option<u32>)>, Error> {
        self.rows
            .next_for_decode(|key, row| self.codec.decode_with_writer(key, row, self.columns))
            .map_err(Error::Engine)?
            .transpose()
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
        IndexEncoding::ExclusionOps(_) | IndexEncoding::IntArray | IndexEncoding::TextPrefix
        | IndexEncoding::JsonbOps | IndexEncoding::JsonbPath | IndexEncoding::Trigram => return Err(Error::Unsupported),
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
    /// Follow heap locators from a tuple range without materializing its entries.
    pub fn tuple(rows: I) -> Self {
        Self { rows, encoding: IndexEncoding::Tuple }
    }

    pub fn locators(mut self, codec: &RowCodec) -> impl Iterator<Item = Result<crate::RowKey, Error>> + use<'_, I> {
        std::iter::from_fn(move || self.next_locator(codec))
    }

    /// A resumable scan owns the relation and borrows its codec for one step.
    pub fn next_locator(&mut self, codec: &RowCodec) -> Option<Result<crate::RowKey, Error>> {
        self.rows.next().map(|entry| {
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

/// Group hits by signed locator block so base rows are visited once, in
/// physical order, regardless of the order of secondary key components.
#[derive(Default)]
pub struct LocatorBitmap(std::collections::BTreeMap<i64, u64>, std::collections::BTreeSet<crate::RowKey>);

/// The decoder and the storage predicate share one immutable window.
struct Targets {
    base: i64,
    mask: std::sync::Arc<Vec<u64>>,
    position: usize,
    bits: u64,
}

impl Iterator for Targets {
    type Item = i64;

    fn next(&mut self) -> Option<Self::Item> {
        while self.bits == 0 {
            self.position += 1;
            self.bits = *self.mask.get(self.position)?;
        }
        let bit = self.bits.trailing_zeros();
        self.bits &= self.bits - 1;
        Some(((self.base + self.position as i64) << 6) | i64::from(bit))
    }
}

impl LocatorBitmap {
    pub fn locator(payload: &[u8]) -> Result<i64, Error> {
        let bytes = payload.first_chunk::<8>().ok_or(Error::InvalidRow)?;
        row_format::decode_signed(bytes)
    }

    pub fn insert(&mut self, payload: &[u8]) -> Result<usize, Error> {
        Ok(self.insert_id(Self::locator(payload)?))
    }

    /// A signed locator consumes space only on the first hit in its block,
    /// whichever index supplied that hit.
    pub fn insert_id(&mut self, id: i64) -> usize {
        let before = self.0.len();
        *self.0.entry(id >> 6).or_default() |= 1 << (id & 63);
        (self.0.len() - before) * size_of::<(i64, u64)>()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty() && self.1.is_empty()
    }

    /// Probe a small intersection by exact (term, locator) key. A single
    /// locator block has at most 64 members. Stop counting after that.
    pub fn small(&self) -> bool {
        self.0.len() + self.1.len() <= 64 && self.cardinality() <= 64
    }

    pub fn retain_keys<E>(&mut self, mut keep: impl FnMut(&[u8]) -> Result<bool, E>) -> Result<(), E> {
        for (block, bits) in &mut self.0 {
            let mut remaining = *bits;
            while remaining != 0 {
                let bit = remaining.trailing_zeros();
                remaining &= remaining - 1;
                if !keep(&key((*block << 6) | i64::from(bit)))? {
                    *bits &= !(1 << bit);
                }
            }
        }
        self.0.retain(|_, bits| *bits != 0);
        for locator in std::mem::take(&mut self.1) {
            if keep(&locator)? {
                self.1.insert(locator);
            }
        }
        Ok(())
    }

    pub fn retained_bytes(&self) -> usize {
        self.0.len() * size_of::<(i64, u64)>()
            + self.1.iter().map(|key| size_of::<crate::RowKey>() + key.len()).sum::<usize>()
    }

    pub fn union(&mut self, other: Self) {
        for (block, bits) in other.0 {
            *self.0.entry(block).or_default() |= bits;
        }
        self.1.extend(other.1);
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

    /// Return newly retained locator bytes. Adjacent signed rows share
    /// one 64-bit block and repeated probes need no additional space.
    pub fn insert_entry(&mut self, codec: &RowCodec, (key, payload): storage_row::ScannedRow) -> Result<usize, Error> {
        self.insert_posting(codec, &key, &payload)
    }

    /// Borrow the posting until its locator has been copied into the bitmap.
    pub fn insert_posting(&mut self, codec: &RowCodec, key: &[u8], payload: &[u8]) -> Result<usize, Error> {
        let locator = codec.index_locator(key, payload)?;
        if codec.compact_primary() {
            self.insert(locator)
        } else if self.1.insert(crate::RowKey::from_slice(locator)) {
            Ok(size_of::<crate::RowKey>() + locator.len())
        } else {
            Ok(0)
        }
    }

    /// Restrict range scans to sufficiently dense signed locators. Return
    /// the original bitmap intact for point probes on every other shape.
    pub fn into_dense(self) -> Result<(DenseLocators, u64), Self> {
        if self.1.is_empty() && self.0.len() >= 2 {
            let (&lo, &head) = self.0.first_key_value().unwrap();
            let (&hi, &tail) = self.0.last_key_value().unwrap();
            let first = (lo << 6) | i64::from(head.trailing_zeros());
            let last = (hi << 6) | i64::from(63 - tail.leading_zeros());
            let count = self.cardinality();
            if count >= 64 && first.abs_diff(last) < count.saturating_mul(8) {
                return Ok((DenseLocators(self.0), count));
            }
        }
        Err(self)
    }

    pub fn keys(mut self) -> impl Iterator<Item = crate::RowKey> {
        let wide = std::mem::take(&mut self.1);
        self.locators().map(|id| crate::RowKey::from_slice(&key(id))).chain(wide)
    }

    fn locators(self) -> impl Iterator<Item = i64> {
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

pub struct DenseLocators(std::collections::BTreeMap<i64, u64>);

/// An exact posting supplies the primary key directly. A lossy one
/// produces the visible heap row for the original predicate.
pub enum PostingHit {
    Covered(i64),
    Candidate(Row, Option<u32>),
}

impl PostingHit {
    fn into_heap(self) -> Result<(Row, Option<u32>), Error> {
        match self {
            Self::Candidate(row, writer) => Ok((row, writer)),
            Self::Covered(_) => Err(Error::InvalidRow),
        }
    }
}

enum Window {
    Covered(i64),
    Heap(i64, Vec<u64>),
}

impl DenseLocators {
    const WORDS: usize = 256;
    pub const MASK_BYTES: usize = Self::WORDS * size_of::<u64>();

    /// One exact posting term has a constant key prefix followed by the
    /// ordered signed primary key. Build only the next heap window. Ranges,
    /// unions and intersections must combine their postings before this step.
    pub fn scan_ordered<'a, R: RowRead>(
        codec: &'a RowCodec, read: &'a R,
        postings: impl Iterator<Item = Result<i64, Error>> + 'a,
        check: &'a mut dyn FnMut() -> error::Result<()>,
    ) -> impl Iterator<Item = Result<(Row, Option<u32>), Error>> + 'a {
        let mut postings = postings.map(|entry| entry.map(|id| (id, false)));
        Self::scan_postings(codec, read, move |_| postings.next().transpose(), check)
            .map(|hit| hit.and_then(PostingHit::into_heap))
    }

    /// Reconsider coverage at each window boundary. One ambiguous posting
    /// must not force an unbounded suffix of otherwise exact matches to read
    /// the heap. Inside a lossy window keep the normal density heuristic.
    pub fn scan_postings<'a, R: RowRead>(
        codec: &'a RowCodec, read: &'a R,
        mut next: impl FnMut(&mut dyn FnMut() -> error::Result<()>) -> Result<Option<(i64, bool)>, Error> + 'a,
        check: &'a mut dyn FnMut() -> error::Result<()>,
    ) -> impl Iterator<Item = Result<PostingHit, Error>> + 'a {
        // A short first window bounds startup work even for LIMIT 1.
        let mut words = 8;
        let mut pending = None;
        Self::scan_windows(codec, read, check, move |check| {
            check().map_err(Error::Engine)?;
            let (first, covered) = match pending.take() {
                Some(hit) => hit,
                None => match next(check)? { Some(hit) => hit, None => return Ok(None) },
            };
            if covered {
                return Ok(Some(Window::Covered(first)));
            }
            let base = first >> 6;
            // Geometric growth across sparse jumps could exceed MASK_BYTES.
            let mut mask = Vec::with_capacity(words);
            mask.push(1 << (first & 63));
            let mut previous = first;
            loop {
                check().map_err(Error::Engine)?;
                // Leave the first locator beyond this window for the next pull.
                let Some(hit @ (id, _)) = next(check)? else { break };
                if (id >> 6) - base >= words as i64 {
                    pending = Some(hit);
                    break;
                }
                if id < previous { return Err(Error::InvalidRow); }
                previous = id;
                let slot = ((id >> 6) - base) as usize;
                if slot >= mask.len() { mask.resize(slot + 1, 0); }
                mask[slot] |= 1 << (id & 63);
            }
            words = Self::WORDS;
            Ok(Some(Window::Heap(base, mask)))
        })
    }

    /// Merge each window of compact locators with one bounded heap scan.
    /// Check the returned keys even when the storage layer prunes gaps.
    pub fn scan<'a, R: RowRead>(
        self, codec: &'a RowCodec, read: &'a R,
        check: &'a mut dyn FnMut() -> error::Result<()>,
    ) -> impl Iterator<Item = Result<(Row, Option<u32>), Error>> + 'a {
        let mut blocks = self.0.into_iter().peekable();
        Self::scan_windows(codec, read, check, move |_| {
            let Some((base, head)) = blocks.next() else { return Ok(None); };
            let mut mask = Vec::with_capacity(Self::WORDS);
            mask.push(head);
            while let Some((block, bits)) = blocks.next_if(|(block, _)| *block - base < Self::WORDS as i64) {
                mask.resize((block - base) as usize, 0);
                mask.push(bits);
            }
            Ok(Some(Window::Heap(base, mask)))
        }).map(|hit| hit.and_then(PostingHit::into_heap))
    }

    fn scan_windows<'a, R: RowRead>(
        codec: &'a RowCodec, read: &'a R,
        check: &'a mut dyn FnMut() -> error::Result<()>,
        mut next: impl FnMut(&mut dyn FnMut() -> error::Result<()>) -> Result<Option<Window>, Error> + 'a,
    ) -> impl Iterator<Item = Result<PostingHit, Error>> + 'a {
        use std::sync::Arc;
        let mut batch: Option<(Option<RowCursor<'a, R::Rows>>, Targets)> = None;
        std::iter::from_fn(move || loop {
            if let Some((heap, targets)) = &mut batch {
                if let Some(id) = targets.next() {
                    return Some(match heap {
                        Some(heap) => heap.advance_to(&key(id), check),
                        None => scan(codec, read, Some(id), Some(id))
                            .and_then(|mut point| point.advance_to(&key(id), check)),
                    }.map(|(row, writer)| PostingHit::Candidate(row, writer)));
                }
            }
            drop(batch.take());
            let (base, mask) = match next(check).transpose()? {
                Ok(Window::Covered(id)) => return Some(Ok(PostingHit::Covered(id))),
                Ok(Window::Heap(base, mask)) => (base, mask),
                Err(err) => return Some(Err(err)),
            };
            let head = mask[0];
            let first = (base << 6) | i64::from(head.trailing_zeros());
            let end = base + mask.len() as i64 - 1;
            let last = (end << 6) | i64::from(63 - mask.last().unwrap().leading_zeros());
            let count = mask.iter().map(|word| u64::from(word.count_ones())).sum::<u64>();
            let mask = Arc::new(mask);
            let targets = Targets { base, mask, position: 0, bits: head };
            if count < 64 || first.abs_diff(last) >= count * 8 {
                batch = Some((None, targets));
                continue;
            }
            let filter = targets.mask.clone();
            let keep = Arc::new(move |bytes: &[u8]| {
                let Ok(id) = row_format::decode_signed(bytes) else { return true };
                filter.get(((id >> 6) - base) as usize).is_some_and(|bits| bits & (1 << (id & 63)) != 0)
            });
            let rows = match read.scan_candidates(&key(first), &key(last), keep) {
                Ok(rows) => rows,
                Err(e) => return Some(Err(Error::Engine(e))),
            };
            let heap = RowCursor { codec, rows, columns: read.columns() };
            batch = Some((Some(heap), targets));
        })
    }
}
