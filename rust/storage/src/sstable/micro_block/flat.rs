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

use super::format::{
    checked_slice, flat_hash_trailer, read_record_header, u16_at, u32_at, u64_at,
    validate_flat_hash_trailer, validate_flat_header, ExpandedSource, Header,
};
use super::hash_index::{Bucket, Buckets};
use super::read::ProjectionCell;
use super::{Cell, Error, Projection, Result, RowRange, RowkeyBound, RowkeyCells};

pub(super) const ROW_HEADER_SIZE: usize = 16;
pub(super) const CLUSTER_COLUMNS: usize = 32;
pub(super) const ROWKEY_INDEPENDENT_MAX: usize = 48;
pub(super) const VAL_NORMAL: u8 = 0;
pub(super) const VAL_OUTROW: u8 = 1;
pub(super) const VAL_NOP: u8 = 2;
pub(super) const VAL_NULL: u8 = 3;
pub(super) const VAL_ENCODING_NORMAL: u8 = 4;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FlatRowInfo {
    pub row_flag: u8,
    pub multi_version_flag: u8,
    pub rowkey_column_count: usize,
    pub column_count: usize,
    pub trans_id: i64,
}

impl FlatRowInfo {
    fn from_header(header: &[u8; ROW_HEADER_SIZE]) -> Result<Self> {
        Ok(Self {
            row_flag: header[1],
            multi_version_flag: header[2],
            rowkey_column_count: header[3] as usize,
            column_count: u16::from_le_bytes([header[4], header[5]]) as usize,
            trans_id: u64_at(header, 8)? as i64,
        })
    }
}

#[derive(Clone, Copy)]
pub(crate) struct FlatLayout {
    pub(super) header_size: usize,
    pub(super) row_data_offset: usize,
    pub(super) row_count: usize,
    pub(super) column_count: usize,
    pub(super) rowkey_column_count: usize,
    pub(super) hash_index_size: u16,
}

impl FlatLayout {
    pub(super) fn from_header(header: Header) -> Self {
        Self {
            header_size: header.header_size,
            row_data_offset: header.row_data_offset,
            row_count: header.row_count,
            column_count: header.column_count,
            rowkey_column_count: header.rowkey_column_count,
            hash_index_size: header.hash_index_size(),
        }
    }
}

/// A validated, uncompressed Flat micro-block borrowing its input storage.
pub struct FlatBlock<'a> {
    bytes: &'a [u8],
    row_data: &'a [u8],
    row_offsets: &'a [[u8; 4]],
    layout: FlatLayout,
    layout_validated: bool,
}

pub(in crate::sstable) struct FlatRow<'a> {
    bytes: &'a [u8],
    info: FlatRowInfo,
    cluster_count: usize,
    cluster_offset_width: usize,
    single_cluster: bool,
    rowkey_independent_cluster: bool,
}

struct Cluster<'a> {
    bytes: &'a [u8],
    column_count: usize,
    serialized_count: usize,
    offset_width: usize,
    column_index_width: usize,
    sparse: bool,
    cell_end: usize,
    offset_array: usize,
    special_array: usize,
}

fn width_from_kind(kind: u8) -> usize {
    [0, 1, 2, 4][usize::from(kind & 0x3)]
}

#[inline]
fn read_flat_uint(bytes: &[u8], offset: usize, width: usize) -> Result<usize> {
    match width {
        0 => Ok(checked_slice(bytes, offset, 0)?.len()),
        1 => bytes.get(offset).copied().map(usize::from).ok_or(Error::InvalidData),
        2 => Ok(usize::from(u16_at(bytes, offset)?)),
        4 => Ok(u32_at(bytes, offset)? as usize),
        _ => Err(Error::InvalidData),
    }
}

impl<'a> FlatBlock<'a> {
    pub(in crate::sstable) fn layout(&self) -> FlatLayout {
        self.layout
    }

    fn from_layout(bytes: &'a [u8], layout: FlatLayout) -> Self {
        // The header parser checked that both sections fit in this block.
        let offsets_end = bytes.len() - usize::from(layout.hash_index_size);
        Self {
            bytes,
            row_data: &bytes[layout.header_size..layout.row_data_offset],
            row_offsets: bytes[layout.row_data_offset..offsets_end].as_chunks::<4>().0,
            layout,
            layout_validated: false,
        }
    }

    // The caller has checked the identity and length of the immutable
    // bytes from which the verified layout was obtained.
    pub(crate) fn from_pinned_layout(bytes: &'a [u8], layout: FlatLayout) -> Self {
        let mut block = Self::from_layout(bytes, layout);
        block.layout_validated = true;
        block
    }

    pub fn new(bytes: &'a [u8]) -> Result<Self> {
        Self::open_expanded(bytes, ExpandedSource::Unchecked)
    }

    pub(in crate::sstable) fn open_expanded(
        bytes: &'a [u8],
        source: ExpandedSource<'_>,
    ) -> Result<Self> {
        let header = read_record_header(bytes)?;
        // The exact uncompressed bytes have already had their Flat envelope
        // and buckets checked before cache admission.
        let checked_flat = matches!(source, ExpandedSource::Cached)
            && header.data_length == header.data_zlength;
        if !checked_flat {
            validate_flat_header(bytes, header)?;
        }
        source.check_integrity(bytes, header)?;
        if !checked_flat {
            validate_flat_hash_trailer(bytes, header.hash_index_size(), header.row_count)?;
        }
        let mut block = Self::from_layout(bytes, FlatLayout::from_header(header));
        block.validate_rows()?;
        block.layout_validated = true;
        Ok(block)
    }

    fn validate_rows(&self) -> Result<()> {
        if self.row_offset(0)? != 0
            || self.row_offset(self.row_count())? != self.row_data.len()
        {
            return Err(Error::InvalidData);
        }
        for row in 0..self.row_count() {
            self.open_row::<true>(row)?.validate_cells()?;
        }
        Ok(())
    }

    pub fn row_count(&self) -> usize {
        self.layout.row_count
    }

    pub fn column_count(&self) -> usize {
        self.layout.column_count
    }

    pub fn copied_input_bytes(&self) -> usize {
        let _ = self.bytes;
        0
    }

    pub(crate) fn hash_bucket(&self, hash: u64) -> Result<Bucket> {
        Buckets::parse(self.hash_trailer()?)?.lookup(hash, self.row_count())
    }

    fn hash_trailer(&self) -> Result<&'a [u8]> {
        flat_hash_trailer(self.bytes, self.layout.hash_index_size)
    }

    fn row_offset(&self, row: usize) -> Result<usize> {
        let bytes = self.row_offsets.get(row).ok_or(Error::InvalidData)?;
        usize::try_from(i32::from_le_bytes(*bytes)).map_err(|_| Error::InvalidData)
    }

    fn row_bytes<const CHECK_LAYOUT: bool>(&self, row: usize) -> Result<&'a [u8]> {
        // The offset table has one sentinel after the last row.
        let [start, end] = self.row_offsets
            .get(row..)
            .and_then(|offsets| offsets.first_chunk::<2>())
            .ok_or(Error::InvalidArgument)?;
        let offset = u32::from_le_bytes(*start) as usize;
        let end = u32::from_le_bytes(*end) as usize;
        if CHECK_LAYOUT && end > i32::MAX as usize {
            return Err(Error::InvalidData);
        }
        self.row_data.get(offset..end).ok_or(Error::InvalidData)
    }

    fn open_row<const CHECK_LAYOUT: bool>(&self, row: usize) -> Result<FlatRow<'a>> {
        let bytes = self.row_bytes::<CHECK_LAYOUT>(row)?;
        let row = FlatRow::open_with_layout::<CHECK_LAYOUT>(bytes)?;
        if CHECK_LAYOUT && row.info.column_count != self.column_count() {
            return Err(Error::InvalidData);
        }
        Ok(row)
    }

    pub(in crate::sstable) fn row(&self, row: usize) -> Result<FlatRow<'a>> {
        if self.layout_validated {
            self.open_row::<false>(row)
        } else {
            let row = self.open_row::<true>(row)?;
            row.validate_cells()?;
            Ok(row)
        }
    }

    // A fixed-width projection opens each row and column cluster only once.
    pub(in crate::sstable) fn cells<const N: usize>(&self, row: usize) -> Result<[Cell<'a>; N]> {
        let mut cells = [Cell::Nop; N];
        let mut dest = cells.iter_mut();
        self.row(row)?.project_cells(0..N, |cell| *dest.next().unwrap() = cell)?;
        Ok(cells)
    }

    pub fn row_info(&self, row: usize) -> Result<FlatRowInfo> {
        if self.layout_validated {
            let header = self.row_bytes::<false>(row)?
                .first_chunk::<ROW_HEADER_SIZE>()
                .ok_or(Error::InvalidData)?;
            FlatRowInfo::from_header(header)
        } else {
            Ok(self.row(row)?.info)
        }
    }

    pub fn cell(&self, row: usize, column: usize) -> Result<Cell<'a>> {
        let parsed = self.row(row)?;
        if column >= self.column_count() {
            return Ok(Cell::Nop);
        }
        parsed.cell(column)
    }

    pub(crate) fn read_rowkey(
        &self,
        row: usize,
        column_count: usize,
        key: &mut RowkeyCells<'a>,
    ) -> Result<()> {
        key.cells.clear();
        self.project_rowkey(row, column_count, |cell| {
            key.cells.push(ProjectionCell::Borrowed(cell));
        })
    }

    pub(crate) fn project_rowkey(
        &self,
        row: usize,
        column_count: usize,
        push: impl FnMut(Cell<'a>),
    ) -> Result<()> {
        let parsed = if self.layout_validated {
            self.open_row::<false>(row)?
        } else {
            self.open_row::<true>(row)?
        };
        if column_count == 0 || column_count > parsed.info.rowkey_column_count {
            return Err(Error::InvalidArgument);
        }
        parsed.project_cells(0..column_count, push)
    }

    pub(crate) fn check_rowkey_range(&self, column_count: usize, range: RowRange) -> Result<()> {
        if range.start > range.end
            || range.end > self.row_count()
            || column_count == 0
            || column_count > self.layout.rowkey_column_count
        {
            return Err(Error::InvalidArgument);
        }
        Ok(())
    }

    pub fn compare_rowkey_by<E: From<Error>>(
        &self,
        row: usize,
        column_count: usize,
        compare: impl FnOnce(&RowkeyCells<'_>) -> core::result::Result<core::cmp::Ordering, E>,
    ) -> core::result::Result<core::cmp::Ordering, E> {
        if column_count == 0 || column_count > self.layout.rowkey_column_count {
            return Err(Error::InvalidArgument.into());
        }
        let mut key = RowkeyCells::new(column_count)?;
        self.read_rowkey(row, column_count, &mut key)?;
        compare(&key)
    }

    /// Return the first row in the range that differs from the query.
    pub fn find_equal_run_end_by<E: From<Error>>(
        &self,
        column_count: usize,
        range: RowRange,
        mut compare: impl FnMut(&RowkeyCells<'_>) -> core::result::Result<core::cmp::Ordering, E>,
    ) -> core::result::Result<usize, E> {
        self.check_rowkey_range(column_count, range)?;
        let mut key = RowkeyCells::new(column_count)?;
        super::rowkey::search_equal_run_end(range, |row| {
            self.read_rowkey(row, column_count, &mut key)?;
            compare(&key)
        })
    }

    pub fn find_rowkey_bound_by<E: From<Error>>(
        &self,
        column_count: usize,
        lower_bound: bool,
        range: RowRange,
        mut compare: impl FnMut(&RowkeyCells<'_>) -> core::result::Result<core::cmp::Ordering, E>,
    ) -> core::result::Result<RowkeyBound, E> {
        self.check_rowkey_range(column_count, range)?;
        let mut key = RowkeyCells::new(column_count)?;
        super::rowkey::search_bound(lower_bound, range, |row| {
            self.read_rowkey(row, column_count, &mut key)?;
            compare(&key)
        })
    }

    pub fn find_rowkey_bound(
        &self,
        keys: &[super::RowkeyValue<'_>],
        kinds: &[super::RowkeyKind],
        uca: &dyn super::UcaTable,
        lower_bound: bool,
        range: RowRange,
    ) -> Result<RowkeyBound> {
        if range.end > self.row_count() {
            return Err(Error::InvalidArgument);
        }
        super::rowkey::find_bound(
            keys,
            kinds,
            lower_bound,
            range,
            self.column_count(),
            |row, column, query, kind| {
                super::rowkey::compare_cell(query, self.cell(row, column)?, kind, uca)
            },
        )
    }

    pub fn project(
        &self,
        rows: &[u32],
        columns: &[u32],
    ) -> Result<(Projection<'a>, Vec<FlatRowInfo>)> {
        let cell_count = rows
            .len()
            .checked_mul(columns.len())
            .ok_or(Error::SizeOverflow)?;
        let mut cells = Vec::new();
        cells
            .try_reserve_exact(cell_count)
            .map_err(|_| Error::SizeOverflow)?;
        let mut row_info = Vec::new();
        row_info
            .try_reserve_exact(rows.len())
            .map_err(|_| Error::SizeOverflow)?;
        for &row in rows {
            row_info.push(self.project_row(row as usize, columns, |cell| {
                cells.push(cell);
            })?);
        }
        Ok((Projection::new(rows.len(), columns.len(), cells), row_info))
    }

    pub(crate) fn project_row(
        &self,
        row: usize,
        columns: &[u32],
        push: impl FnMut(Cell<'a>),
    ) -> Result<FlatRowInfo> {
        self.project_row_columns(row, columns, |&column| column as usize, push)
    }

    pub(crate) fn project_row_columns<T>(
        &self,
        row: usize,
        columns: &[T],
        column_index: impl Fn(&T) -> usize,
        mut push: impl FnMut(Cell<'a>),
    ) -> Result<FlatRowInfo> {
        let parsed = self.row(row)?;
        if let [column] = columns {
            push(parsed.cell(column_index(column))?);
        } else {
            parsed.project_cells(columns.iter().map(column_index), push)?;
        }
        Ok(parsed.info)
    }
}

impl<'a> FlatRow<'a> {

    fn open_with_layout<const CHECK_LAYOUT: bool>(bytes: &'a [u8]) -> Result<Self> {
        let header = bytes.first_chunk::<ROW_HEADER_SIZE>().ok_or(Error::InvalidData)?;
        if CHECK_LAYOUT && (header[0] != 0 || header[6] & 0xf8 != 0 || header[7] != 0) {
            return Err(Error::InvalidData);
        }
        let info = FlatRowInfo::from_header(header)?;
        let cluster_offset_width = width_from_kind(header[6]);
        let single_cluster = header[6] & 0x4 != 0;
        let rowkey_independent_cluster =
            (CLUSTER_COLUMNS..=ROWKEY_INDEPENDENT_MAX).contains(&info.rowkey_column_count);
        if CHECK_LAYOUT && (info.column_count == 0 || info.rowkey_column_count > info.column_count) {
            return Err(Error::InvalidData);
        }
        let cluster_count = if single_cluster {
            1
        } else if rowkey_independent_cluster {
            1 + info.column_count.saturating_sub(info.rowkey_column_count).div_ceil(CLUSTER_COLUMNS)
        } else {
            info.column_count.div_ceil(CLUSTER_COLUMNS)
        };
        // The column count is stored as u16 and an offset is at most four bytes.
        let cluster_offset_length = cluster_count * cluster_offset_width;
        if ROW_HEADER_SIZE + cluster_offset_length >= bytes.len() {
            return Err(Error::InvalidData);
        }
        Ok(Self {
            bytes,
            info,
            cluster_count,
            cluster_offset_width,
            single_cluster,
            rowkey_independent_cluster,
        })
    }

    fn validate_cells(&self) -> Result<()> {
        for cluster in 0..self.cluster_count {
            self.cluster(cluster)?.validate_cells()?;
        }
        Ok(())
    }

    fn cluster_column_count(&self, cluster: usize) -> Result<usize> {
        if self.single_cluster {
            return Ok(self.info.column_count);
        }
        let start = if self.rowkey_independent_cluster {
            if cluster == 0 {
                return Ok(self.info.rowkey_column_count);
            }
            self.info.rowkey_column_count + (cluster - 1) * CLUSTER_COLUMNS
        } else {
            cluster * CLUSTER_COLUMNS
        };
        self.info
            .column_count
            .checked_sub(start)
            .map(|remaining| remaining.min(CLUSTER_COLUMNS))
            .ok_or(Error::InvalidData)
    }

    fn cluster(&self, cluster: usize) -> Result<Cluster<'a>> {
        if cluster >= self.cluster_count {
            return Err(Error::InvalidArgument);
        }
        let offset_array = self.bytes.len() - self.cluster_count * self.cluster_offset_width;
        let start = if cluster == 0 {
            ROW_HEADER_SIZE
        } else {
            read_flat_uint(
                self.bytes,
                offset_array + cluster * self.cluster_offset_width,
                self.cluster_offset_width,
            )?
        };
        let end = if cluster + 1 == self.cluster_count {
            offset_array
        } else {
            read_flat_uint(
                self.bytes,
                offset_array + (cluster + 1) * self.cluster_offset_width,
                self.cluster_offset_width,
            )?
        };
        if start < ROW_HEADER_SIZE || end < start || end > offset_array {
            return Err(Error::InvalidData);
        }
        Cluster::open(
            checked_slice(self.bytes, start, end - start)?,
            self.cluster_column_count(cluster)?,
            self.single_cluster,
        )
    }

    pub(in crate::sstable) fn cell(&self, column: usize) -> Result<Cell<'a>> {
        if column >= self.info.column_count {
            return Ok(Cell::Nop);
        }
        let (cluster, local_column) = self.column_location(column);
        self.cluster(cluster)?.cell(local_column)
    }

    fn project_cells(
        &self,
        columns: impl IntoIterator<Item = usize>,
        mut push: impl FnMut(Cell<'a>),
    ) -> Result<()> {
        let mut cached_cluster = None;
        for column in columns {
            if column >= self.info.column_count {
                push(Cell::Nop);
                continue;
            }
            let (index, local_column) = self.column_location(column);
            let cluster = match &mut cached_cluster {
                Some((cached_index, cluster)) if *cached_index == index => cluster,
                cache => &mut cache.insert((index, self.cluster(index)?)).1,
            };
            cluster.cell_with(local_column, &mut push)?;
        }
        Ok(())
    }

    fn column_location(&self, column: usize) -> (usize, usize) {
        if self.single_cluster
            || (self.rowkey_independent_cluster && column < self.info.rowkey_column_count)
        {
            (0, column)
        } else if self.rowkey_independent_cluster {
            let column = column - self.info.rowkey_column_count;
            (1 + column / CLUSTER_COLUMNS, column % CLUSTER_COLUMNS)
        } else {
            (column / CLUSTER_COLUMNS, column % CLUSTER_COLUMNS)
        }
    }
}

impl<'a> Cluster<'a> {
    fn open(bytes: &'a [u8], column_count: usize, single_cluster: bool) -> Result<Self> {
        if bytes.len() < 2 || column_count == 0 {
            return Err(Error::InvalidData);
        }
        let mask = bytes[1];
        if !single_cluster && bytes[0] as usize != column_count {
            return Err(Error::InvalidData);
        }
        let sparse = mask & 0x4 != 0;
        let serialized_count = if sparse {
            ((mask >> 4) & 0x3) as usize
        } else {
            column_count
        };
        if serialized_count > column_count {
            return Err(Error::InvalidData);
        }
        let offset_width = width_from_kind(mask);
        let column_index_width = if sparse {
            usize::from((mask >> 3) & 0x1)
        } else {
            0
        };
        // The serialized count is bounded by the row's u16 column count.
        let column_index_length = column_index_width * serialized_count;
        let offset_length = offset_width * serialized_count;
        let special_length = serialized_count.div_ceil(2);
        let tail_length = column_index_length + offset_length + special_length;
        let cell_end = bytes.len().checked_sub(tail_length).ok_or(Error::InvalidData)?;
        let offset_array = cell_end + column_index_length;
        if cell_end < 2 {
            return Err(Error::InvalidData);
        }
        let cluster = Self {
            bytes,
            column_count,
            serialized_count,
            offset_width,
            column_index_width,
            sparse,
            cell_end,
            offset_array,
            special_array: bytes.len() - special_length,
        };
        if sparse {
            let mut previous = None;
            for index in 0..serialized_count {
                let column = cluster.sparse_column(index)?;
                if column >= column_count || previous.is_some_and(|prev| column <= prev) {
                    return Err(Error::InvalidData);
                }
                previous = Some(column);
            }
        }
        Ok(cluster)
    }

    fn validate_cells(&self) -> Result<()> {
        for index in 0..self.serialized_count {
            self.decode_serialized(index, |_| ())?;
        }
        Ok(())
    }

    fn sparse_column(&self, index: usize) -> Result<usize> {
        read_flat_uint(
            self.bytes,
            self.cell_end + index * self.column_index_width,
            self.column_index_width,
        )
    }

    fn special_value(&self, index: usize) -> Result<u8> {
        let packed = *self
            .bytes
            .get(self.special_array + index / 2)
            .ok_or(Error::InvalidData)?;
        Ok((packed >> ((index % 2) * 4)) & 0x0f)
    }

    fn decode_serialized<T>(
        &self,
        index: usize,
        consume: impl FnOnce(Cell<'a>) -> T,
    ) -> Result<T> {
        if index >= self.serialized_count {
            return Err(Error::InvalidArgument);
        }
        let position = self.offset_array + index * self.offset_width;
        let (start, end) = if index + 1 == self.serialized_count {
            (read_flat_uint(self.bytes, position, self.offset_width)?, self.cell_end)
        } else {
            match self.offset_width {
                1 => {
                    let pair = u16_at(self.bytes, position)?;
                    (usize::from(pair as u8), usize::from((pair >> 8) as u8))
                }
                2 => {
                    let pair = u32_at(self.bytes, position)?;
                    (usize::from(pair as u16), (pair >> 16) as usize)
                }
                4 => {
                    let pair = u64_at(self.bytes, position)?;
                    (pair as u32 as usize, (pair >> 32) as usize)
                }
                _ => return Err(Error::InvalidData),
            }
        };
        if start < 2 || end > self.cell_end {
            return Err(Error::InvalidData);
        }
        let bytes = self.bytes.get(start..end).ok_or(Error::InvalidData)?;
        let cell = match self.special_value(index)? {
            VAL_NORMAL => Cell::Bytes(bytes),
            VAL_OUTROW => Cell::Outrow(bytes),
            VAL_NOP => Cell::Nop,
            VAL_NULL => Cell::Null,
            VAL_ENCODING_NORMAL => match *bytes {
                [a] => Cell::UInt(u64::from(a)),
                [a, b] => Cell::UInt(u64::from(u16::from_le_bytes([a, b]))),
                [a, b, c, d] => Cell::UInt(u64::from(u32::from_le_bytes([a, b, c, d]))),
                _ => return Err(Error::InvalidData),
            },
            _ => return Err(Error::InvalidData),
        };
        Ok(consume(cell))
    }

    fn cell(&self, column: usize) -> Result<Cell<'a>> {
        self.cell_with(column, core::convert::identity)
    }

    fn cell_with<T>(&self, column: usize, consume: impl FnOnce(Cell<'a>) -> T) -> Result<T> {
        if column >= self.column_count {
            return Err(Error::InvalidArgument);
        }
        let serialized = if self.sparse {
            let mut found = None;
            for index in 0..self.serialized_count {
                let stored_column = self.sparse_column(index)?;
                if stored_column == column {
                    found = Some(index);
                    break;
                } else if stored_column > column {
                    break;
                }
            }
            found
        } else {
            Some(column)
        };
        match serialized {
            Some(index) => self.decode_serialized(index, consume),
            None => Ok(consume(Cell::Nop)),
        }
    }
}
