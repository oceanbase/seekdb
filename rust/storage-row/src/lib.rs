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

//! Borrowed access and transformations for rows ordered by physical column ID.
mod directory;
pub use directory::image_size;
mod encode;
mod fault;
pub use fault::catalog_step;
mod layout;
mod mutation;
mod version;
mod write;
pub use write::{StatementWrite, WriteFailure};
pub use mutation::{Dml, Mutation, RowData};
/// Bootstrap root shared by the catalog and transaction metadata codecs.
pub const METADATA_TABLET: TabletId = TabletId(1);

pub use version::{FrozenRowVersion, FrozenTabletData, ScanRange, TabletId, TxId, WriteTarget};
pub use layout::{Column, Layout, StorageType};
pub use encode::{Encoder, ImageWriter, Selection, IMAGE_HEADER_BYTES, field_size};

const FORMAT: [u8; 4] = (-1_i32).to_be_bytes();
const HEADER: usize = 8;
const INROW_LOB: u32 = 1 << 30;

/// Owned ordered key. Compact integer keys stay inline through the write and scan paths.
pub type RowKey = smallvec::SmallVec<[u8; 16]>;

/// Sorted, distinct physical keys projected from one base row. Ordinary
/// indexes produce at most one entry, which stays inline.
pub type IndexRows = smallvec::SmallVec<[IndexRow; 1]>;

/// Secondary index entries point to the primary key. Covering indexes
/// append a row image of their non-key columns to that locator.
#[derive(PartialEq)]
pub struct IndexRow {
    pub key: Vec<u8>,
    pub value: Option<Vec<u8>>,
}

impl IndexRow {
    pub fn key_only(key: Vec<u8>) -> Self {
        Self { key, value: None }
    }

    pub fn value_or<'a>(&'a self, primary: &'a [u8]) -> &'a [u8] {
        self.value.as_deref().unwrap_or(primary)
    }
}

pub struct Fields<'a> {
    bytes: &'a [u8],
    remaining: u32,
    previous: u32,
    directory: &'a [directory::Offset],
}

impl<'a> Fields<'a> {
    pub fn new(row: &'a [u8]) -> Option<Self> {
        let (header, bytes) = row.split_at_checked(HEADER)?;
        let remaining = u32::from_be_bytes(header[4..].try_into().ok()?);
        let (bytes, directory) = if header[..4] == FORMAT {
            (bytes, &[][..])
        } else {
            directory::split(header, bytes, remaining)?
        };
        (remaining as usize <= bytes.len() / HEADER)
            .then_some(Self { bytes, remaining, previous: 0, directory })
    }

    /// Read the encoded field, including its header. Outer None signals malformed input.
    #[inline]
    pub fn next_encoded_field(&mut self) -> Option<Option<(u32, &'a [u8])>> {
        if self.remaining == 0 {
            return self.bytes.is_empty().then_some(None);
        }
        if !self.directory.is_empty() {
            self.check_boundary()?;
        }
        let header = self.bytes.get(..HEADER)?;
        let id = u32::from_be_bytes(header[..4].try_into().ok()?);
        let tag = u32::from_be_bytes(header[4..].try_into().ok()?);
        let length = if tag == 0 { 0 } else { (tag & !INROW_LOB).checked_sub(1)? };
        if id <= self.previous || length >= 1 << 29 {
            return None;
        }
        let (field, rest) = self.bytes.split_at_checked(HEADER + length as usize)?;
        self.previous = id;
        self.bytes = rest;
        self.remaining -= 1;
        Some(Some((id, field)))
    }
}

pub fn visit_update(
    before: &[u8], delta: &[u8], mut emit: impl FnMut(&[u8]),
) -> Option<()> {
    let mut base = Fields::new(before)?;
    if base.remaining == 0 {
        return None;
    }
    let mut updates = Fields::new(delta)?;
    let mut change = updates.next_encoded_field()?;
    while let Some((id, field)) = base.next_encoded_field()? {
        match change {
            Some((col, _)) if col < id => return None,
            Some((col, replacement)) if col == id => {
                emit(replacement);
                change = updates.next_encoded_field()?;
            }
            _ => emit(field),
        }
    }
    change.is_none().then_some(())
}

pub fn valid_delta(delta: &[u8]) -> bool {
    let Some(mut fields) = Fields::new(delta) else { return false };
    if fields.remaining == 0 {
        return false;
    }
    while let Some(Some(_)) = fields.next_encoded_field() {}
    fields.remaining == 0 && fields.bytes.is_empty()
}

pub fn valid_update(before: &[u8], delta: &[u8]) -> bool {
    visit_update(before, delta, |_| {}).is_some()
}

pub fn merge(before: &[u8], delta: &[u8]) -> Option<Vec<u8>> {
    let mut row = Vec::with_capacity(before.len());
    row.extend_from_slice(before.get(..HEADER)?);
    row[..4].copy_from_slice(&FORMAT);
    visit_update(before, delta, |field| row.extend_from_slice(field))?;
    directory::finish(row)
}

/// Combine projected column images. For an overlapping column, use the
/// value from `updates`, including an explicit NULL value.
pub fn overlay(base: &[u8], updates: &[u8]) -> Option<Vec<u8>> {
    let mut older = Fields::new(base)?;
    let mut newer = Fields::new(updates)?;
    let mut left = older.next_encoded_field()?;
    let mut right = newer.next_encoded_field()?;
    let mut row = Vec::with_capacity(base.len().max(updates.len()));
    row.extend_from_slice(&FORMAT);
    row.extend_from_slice(&0u32.to_be_bytes());
    let mut count = 0_u32;
    while left.is_some() || right.is_some() {
        let field = match (left, right) {
            (Some((id, field)), Some((next, _))) if id < next => {
                left = older.next_encoded_field()?;
                field
            }
            (previous, Some((id, field))) => {
                if previous.is_some_and(|(prev, _)| prev == id) {
                    left = older.next_encoded_field()?;
                }
                right = newer.next_encoded_field()?;
                field
            }
            (Some((_, field)), None) => {
                left = older.next_encoded_field()?;
                field
            }
            (None, None) => unreachable!("at least one column remains"),
        };
        row.extend_from_slice(field);
        count = count.checked_add(1)?;
    }
    row[4..8].copy_from_slice(&count.to_be_bytes());
    directory::finish(row)
}

/// Fill sorted, unique column IDs from newest to oldest in one snapshot.
/// A present field may contain SQL NULL. An absent field remains unfilled.
pub struct ProjectedRow<'a> {
    columns: &'a [u32],
    values: Vec<Option<&'a [u8]>>,
    remaining: usize,
}

impl<'a> ProjectedRow<'a> {
    pub fn new(columns: &'a [u32]) -> Self {
        Self { columns, values: vec![None; columns.len()], remaining: columns.len() }
    }

    pub fn fill(&mut self, id: u32, field: &'a [u8]) {
        if let Ok(index) = self.columns.binary_search(&id) {
            if self.values[index].is_none() {
                self.values[index] = Some(field);
                self.remaining -= 1;
            }
        }
    }

    pub fn is_complete(&self) -> bool {
        self.remaining == 0
    }

    pub fn fill_row(&mut self, row: &'a [u8]) -> Option<()> {
        let mut fields = Fields::new(row)?;
        // A missing ID can advance us onto a later requested field. Keep
        // that result and leave the missing ID open for an older version.
        if self.remaining <= fields.directory.len() {
            for (index, &id) in self.columns.iter().enumerate() {
                if self.values[index].is_some() || id <= fields.previous {
                    continue;
                }
                fields.seek(id)?;
                while fields.previous < id {
                    let Some((actual, field)) = fields.next_encoded_field()? else {
                        return Some(());
                    };
                    if actual >= id {
                        self.fill(actual, field);
                    }
                }
            }
            return Some(());
        }
        while !self.is_complete() {
            let Some((id, field)) = fields.next_encoded_field()? else { break };
            self.fill(id, field);
        }
        Some(())
    }

    pub fn encode(self) -> Option<Vec<u8>> {
        let count = (self.columns.len() - self.remaining) as u32;
        let values = self.values.into_iter().flatten();
        let plain = HEADER + values.clone().map(<[u8]>::len).sum::<usize>();
        let mut row = Vec::with_capacity(image_size(plain, count as usize));
        row.extend_from_slice(&FORMAT);
        row.extend_from_slice(&count.to_be_bytes());
        for field in values {
            row.extend_from_slice(field);
        }
        directory::finish(row)
    }
}

/// Project a complete row with its sorted overrides. An empty projection
/// requests all fields. A NULL field remains present in the result.
pub fn project<'a>(
    base_row: &'a [u8],
    overrides: impl Iterator<Item = (u32, &'a [u8])>,
    columns: &'a [u32],
    materialized_bytes: usize,
) -> Option<Vec<u8>> {
    if !columns.is_empty() {
        let mut row = ProjectedRow::new(columns);
        for (id, field) in overrides {
            row.fill(id, field);
        }
        row.fill_row(base_row)?;
        return row.encode();
    }
    let mut base = Fields::new(base_row)?;
    let mut row = Vec::with_capacity(materialized_bytes);
    row.extend_from_slice(&FORMAT);
    row.extend_from_slice(&0_u32.to_be_bytes());
    let mut overrides = overrides.peekable();
    let mut count = 0_u32;
    while let Some((id, base_field)) = base.next_encoded_field()? {
        let field = overrides.next_if(|(column, _)| *column == id)
            .map_or(base_field, |(_, field)| field);
        row.extend_from_slice(field);
        count += 1;
    }
    row[4..8].copy_from_slice(&count.to_be_bytes());
    directory::finish(row)
}

/// Maximum encoded row size supported by the storage format.
pub const MAX_ROW_BYTES: usize = 16 * 1024 * 1024 - 1;

pub type ScannedRow = (Vec<u8>, std::sync::Arc<[u8]>);

/// Borrow a physical row during the callback. Only an immutable, shared
/// image can supply an owner for fields retained beyond this pull.
#[derive(Clone, Copy)]
pub enum RowView<'a> {
    Borrowed(&'a [u8]),
    Shared(&'a std::sync::Arc<[u8]>),
    /// The decoder must apply the selection to this complete row.
    Unprojected(&'a std::sync::Arc<[u8]>),
}

impl<'a> RowView<'a> {
    pub fn bytes(self) -> &'a [u8] {
        match self {
            Self::Borrowed(row) => row,
            Self::Shared(row) | Self::Unprojected(row) => row,
        }
    }
}

/// A layout decoder can consume selected fields directly while a batch
/// is pinned. Only an image may have an owner that survives the callback.
#[derive(Clone, Copy)]
pub enum RowInput<'a> {
    Image(RowView<'a>),
    Columns {
        generation: u32,
        writer: Option<u32>,
        fields: &'a [(u32, Option<&'a [u8]>)],
    },
}

impl<'a> From<RowView<'a>> for RowInput<'a> {
    fn from(row: RowView<'a>) -> Self {
        Self::Image(row)
    }
}

/// Pull a single encoded row for immediate decoding, or use Iterator::next
/// when the caller needs to keep the encoded bytes across cursor advances.
pub trait RowScan: Iterator<Item = error::Result<ScannedRow>> {
    fn next_with<T>(&mut self, visit: impl FnMut(&[u8], RowView<'_>) -> T) -> error::Result<Option<T>>;

    /// Immediate layout decoding can apply the projection in place.
    /// Raw callbacks and Iterator::next always receive projected bytes.
    fn next_for_decode<T>(&mut self, mut visit: impl FnMut(&[u8], RowInput<'_>) -> T) -> error::Result<Option<T>> {
        self.next_with(|key, row| visit(key, row.into()))
    }

    /// Check before each pull, including the final probe for exhaustion.
    /// A failed check leaves the row pending. A failed visit consumes it.
    /// The outer result reports storage failure. The inner result belongs
    /// to the consumer, which can resume after an interruption.
    fn visit_for_decode<E>(
        &mut self, limit: usize, mut check: impl FnMut() -> Result<(), E>,
        mut visit: impl FnMut(&[u8], RowInput<'_>) -> Result<(), E>,
    ) -> error::Result<Result<usize, E>> {
        for count in 0..limit {
            if let Err(e) = check() { return Ok(Err(e)); }
            let Some(result) = self.next_for_decode(&mut visit)? else { return Ok(Ok(count)) };
            if let Err(e) = result { return Ok(Err(e)); }
        }
        Ok(Ok(limit))
    }
}

// Resumable scans own a page so they can release the underlying read view.
impl<I: Iterator<Item = error::Result<ScannedRow>> + ?Sized> RowScan for Box<I> {
    fn next_with<T>(&mut self, mut visit: impl FnMut(&[u8], RowView<'_>) -> T) -> error::Result<Option<T>> {
        Ok(self.next().transpose()?.map(|(key, value)| visit(&key, RowView::Shared(&value))))
    }
}

/// A pure predicate on a logical key, identical for every version of the key.
pub type KeyFilter = std::sync::Arc<dyn Fn(&[u8]) -> bool + Send + Sync>;

/// A read view pinned to one tablet and one projection.
pub trait RowRead {
    type Rows: RowScan;

    fn columns(&self) -> Option<&[u32]>;
    fn contains_key(&self, key: &[u8]) -> error::Result<bool>;
    fn scan(&self, range: ScanRange<'_>) -> error::Result<Self::Rows>;

    /// Advisory pruning for a bounded set of candidates. The consumer must
    /// still match the keys returned by an unfiltered scan or memory overlay.
    fn scan_candidates(&self, first: &[u8], last: &[u8], _keep: KeyFilter) -> error::Result<Self::Rows> {
        use std::ops::Bound::Included;
        self.scan(ScanRange { lower: Included(first), upper: Included(last), reverse: false, limit: usize::MAX })
    }
}
