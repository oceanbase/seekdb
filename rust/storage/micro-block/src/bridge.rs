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

use crate::format::{
    self, Header, ALL_LOB_IN_ROW, CONTAINS_HASH_INDEX, CONTAIN_UNCOMMITTED_ROWS, FLAT_ROW_STORE,
    HAS_STRING_OUT_ROW, IS_LAST_ROW_LAST_FLAG, SINGLE_VERSION_ROWS,
};
use crate::read::PaxLayout;
use crate::{
    Block, BlockWriter, BorrowedDatum, Cell, ColumnSpec, Error, FlatBlock, FlatDatum, FlatRowInfo,
    FlatWriter, FlatWriterConfig, Result, RowRange, WriterConfig,
};

// Keep the row-key range and callbacks explicit at the CXX boundary.
#[allow(clippy::too_many_arguments)]
#[cxx::bridge(namespace = "oceanbase::blocksstable::micro_block")]
mod ffi {
    enum Code {
        Ok,
        InvalidArgument,
        InvalidData,
        ChecksumMismatch,
        Unsupported,
        OutputTooSmall,
        SizeOverflow,
        Frozen,
    }

    enum RecordReadMode {
        Header,
        CheckedHeader,
        StoredRecord,
        StoredPrefix,
    }

    enum ExpandedOrigin {
        Unchecked,
        CheckedStorage,
    }

    #[derive(Default)]
    struct RecordMetadata {
        header_size: u32,
        stored_size: u64,
        expanded_size: u64,
        column_count: u16,
        rowkey_column_count: u16,
        row_count: u32,
        row_store_type: u8,
        original_length: i32,
        max_merged_trans_version: i64,
        data_length: u32,
        data_zlength: u32,
        data_checksum: u64,
        has_column_checksum: bool,
        has_string_out_row: bool,
        all_lob_in_row: bool,
        contains_hash_index: bool,
        has_min_merged_trans_version: bool,
        min_merged_trans_version: i64,
        single_version_rows: bool,
        contain_uncommitted_rows: bool,
        is_last_row_last_flag: bool,
    }

    struct RecordResult {
        code: Code,
        metadata: RecordMetadata,
    }

    struct RewrittenPrefix {
        code: Code,
        bytes: Vec<u8>,
        metadata: RecordMetadata,
    }

    enum InputKind {
        Bytes,
        Null,
        Nop,
        Outrow,
    }

    enum CellKind {
        Borrowed,
        Null,
        Nop,
        UInt,
        Decoded,
        Outrow,
    }

    struct BridgeColumn {
        obj_type: u8,
        fixed_length: u32,
    }

    struct InputCell {
        pointer: usize,
        length: u32,
        kind: InputKind,
    }

    struct CellDesc {
        kind: CellKind,
        obj_type: u8,
        offset: u64,
        length: u32,
        value: u64,
    }

    struct FlatCellDesc {
        offset_or_value: u64,
        length: u32,
        kind: CellKind,
    }

    struct LayoutAdmission {
        code: Code,
        row_store_type: u8,
        layout: [u32; 7],
    }

    #[derive(Default)]
    struct FlatRowMeta {
        row_flag: u8,
        multi_version_flag: u8,
        trans_id: i64,
    }

    #[derive(Default)]
    struct FinishOptions {
        single_version_rows: bool,
        contain_uncommitted_rows: bool,
        is_last_row_last_flag: bool,
        has_string_out_row: bool,
        all_lob_in_row: bool,
        has_min_merged_trans_version: bool,
        min_merged_trans_version: i64,
        max_merged_trans_version: i64,
    }

    struct AppendResult {
        code: Code,
        accepted_rows: usize,
        is_full: bool,
        hash_error: i32,
    }

    struct WriterStatsResult {
        code: Code,
        block_size: u64,
        original_size: u64,
    }

    struct BuildResult<'a> {
        code: Code,
        payload: &'a [u8],
        pending: *mut PendingRecord,
        metadata: RecordMetadata,
        original_size: u64,
        encoded_body_size: u64,
    }

    struct SealedPrefix<'a> {
        code: Code,
        bytes: &'a [u8],
        metadata: RecordMetadata,
    }

    struct BatchResult {
        code: Code,
        cells: Vec<CellDesc>,
        data: Vec<u8>,
        flat_cells: Vec<FlatCellDesc>,
        row_meta: Vec<FlatRowMeta>,
    }

    struct CountResult {
        code: Code,
        count: u64,
    }

    enum ReaderFormat {
        Flat,
        Pax,
    }

    struct ReaderBlock<'a> {
        bytes: &'a [u8],
        proof: &'a [u32],
        format: ReaderFormat,
    }

    enum ProjectionKind {
        Explicit,
        All,
        Bound,
    }

    struct ReaderProjection<'a> {
        kind: ProjectionKind,
        columns: &'a [i32],
    }

    struct ReaderInfo {
        code: Code,
        row_count: u32,
        column_count: u16,
        rowkey_column_count: u16,
        original_length: i32,
        has_lob_out_row: bool,
        single_version_rows: bool,
        contain_uncommitted_rows: bool,
    }

    struct RowResult<'a> {
        code: Code,
        meta: FlatRowMeta,
        flat_cells: &'a [FlatCellDesc],
        cells: &'a [CellDesc],
        data: &'a [u8],
    }

    enum RowkeySearch {
        LowerBound,
        UpperBound,
        Compare,
        EqualRunEnd,
        Exact,
    }

    struct LocateResult {
        code: Code,
        compare_error: i32,
        ordering: i32,
        row: u32,
        equal: bool,
        multi_version_flag: u8,
    }

    #[derive(Default)]
    struct WriterOptions {
        column_count: u32,
        block_size_upper_bound: u64,
        build_hash_index: bool,
        rowkey_column_count: u32,
        row_store_type: u8,
        need_column_checksums: bool,
        micro_block_size: u64,
        macro_block_size: u64,
        minimum_data_limit: u64,
        expand_percent: u64,
        minimum_rows: u64,
        encoding_granularity: u64,
    }

    #[derive(Default)]
    struct AppendOptions {
        block_size_upper_bound: u64,
        rowkey_column_count: u32,
        row_meta: FlatRowMeta,
        skip_hash_index: bool,
        ends_rowkey: bool,
    }

    unsafe extern "C++" {
        include!("rust/storage/micro-block/include/rowkey_callbacks.h");
        type RowkeyComparator;
        type RowkeyHasher;

        fn hash(self: &RowkeyHasher, value: &mut u64) -> i32;

        fn run(
            self: &RowkeyComparator,
            cells: &[CellDesc],
            decoded: &[u8],
            ordering: &mut i32,
        ) -> i32;
    }

    extern "Rust" {
        fn read_record(bytes: &[u8], mode: RecordReadMode) -> RecordResult;
        fn accumulate_record_column_checksums(prefix: &[u8], sums: &mut [i64]) -> Code;
        fn rewrite_record_column_checksums(
            source_prefix: &[u8],
            column_count: u16,
            checksums: &[u64],
        ) -> RewrittenPrefix;
        type PendingRecord;
        /// A pending record borrows its prefix from the writer. For an existing
        /// record, the caller supplies its source prefix and output storage.
        unsafe fn seal_record<'a>(
            pending: *mut PendingRecord,
            source: &[u8],
            out: &'a mut [u8],
            stored_payload: &[u8],
        ) -> SealedPrefix<'a>;

        type Writer;
        fn new_writer() -> Box<Writer>;
        fn init_writer(
            writer: &mut Writer,
            columns: Vec<BridgeColumn>,
            options: WriterOptions,
        ) -> Code;

        /// Cells and the optional rowkey hasher are borrowed for this call.
        unsafe fn append_row(
            writer: &mut Writer,
            cells: &[InputCell],
            options: AppendOptions,
            hasher: *const RowkeyHasher,
        ) -> AppendResult;

        /// The writer owns the returned record until its next finish or drop.
        unsafe fn finish_writer<'a>(
            writer: &'a mut Writer,
            options: FinishOptions,
            column_checksums: &[u64],
        ) -> BuildResult<'a>;

        /// A null writer requests statistics for an empty Flat writer.
        unsafe fn writer_stats(
            writer: *const Writer,
            expand_percent: u64,
            empty_columns: usize,
            column_checksums: bool,
        ) -> WriterStatsResult;

        /// CheckedStorage uses the exact output of expanding a checked stored record.
        unsafe fn admit_expanded_layout(block: &[u8], origin: ExpandedOrigin) -> LayoutAdmission;

        type Reader;
        fn new_reader() -> Box<Reader>;
        /// Proofs belong to the exact pinned bytes. Flat metadata-only binds
        /// can pass a null reader. A reader retains a plan until its next bind.
        unsafe fn bind_reader(
            reader: *mut Reader,
            block: ReaderBlock<'_>,
            projection: ReaderProjection<'_>,
        ) -> ReaderInfo;

        /// Explicit Flat reads write into caller-provided cells. Bound plans and
        /// PAX reads borrow reader scratch until its next mutable call.
        unsafe fn read_row<'a>(
            reader: *mut Reader,
            block: ReaderBlock<'_>,
            row: u32,
            projection: ReaderProjection<'_>,
            flat_output: &'a mut [FlatCellDesc],
        ) -> RowResult<'a>;

        unsafe fn read_batch(
            reader: *const Reader,
            block: ReaderBlock<'_>,
            rows: &[u32],
            columns: &[u32],
        ) -> BatchResult;

        fn count_non_null(reader: &Reader, block: &[u8], rows: &[u32], column: u32) -> CountResult;

        /// The callbacks borrow the query and run synchronously. Exact Flat
        /// searches invoke the hasher only if the block has a hash index.
        unsafe fn locate_rowkey(
            reader: *const Reader,
            block: ReaderBlock<'_>,
            column_count: u32,
            search: RowkeySearch,
            range_start: u32,
            range_end: u32,
            comparator: &RowkeyComparator,
            hasher: *const RowkeyHasher,
        ) -> LocateResult;
    }
}

// Writer is already boxed, so store the active codec inline.
#[allow(clippy::large_enum_variant)]
enum WriterCodec {
    Flat(FlatWriter),
    Pax(BlockWriter),
}

struct Writer {
    codec: Option<WriterCodec>,
    pending: PendingRecord,
}

fn new_writer() -> Box<Writer> {
    Box::new(Writer {
        codec: None,
        pending: PendingRecord { record: None, sealed: false },
    })
}

fn init_writer(
    writer: &mut Writer,
    columns: Vec<ffi::BridgeColumn>,
    options: ffi::WriterOptions,
) -> ffi::Code {
    let result = (|| {
        let to_size = |value| usize::try_from(value).map_err(|_| Error::SizeOverflow);
        if options.row_store_type == FLAT_ROW_STORE {
            let config = FlatWriterConfig {
                column_count: options.column_count as usize,
                rowkey_column_count: options.rowkey_column_count as usize,
                micro_block_size_limit: to_size(options.micro_block_size)?,
                block_size_upper_bound: to_size(options.block_size_upper_bound)?,
                need_column_checksums: options.need_column_checksums,
                build_hash_index: options.build_hash_index,
            };
            return FlatWriter::new(config).map(WriterCodec::Flat);
        }
        let row_store_type = crate::RowStoreType::try_from(options.row_store_type)?;
        let specs = columns
            .iter()
            .map(|column| ColumnSpec {
                obj_type: column.obj_type,
                fixed_length: (column.fixed_length != 0).then_some(column.fixed_length as usize),
                enable_bit_packing: row_store_type == crate::RowStoreType::Encoding,
            })
            .collect();
        let mut config = WriterConfig::new(specs, options.rowkey_column_count as usize);
        config.row_store_type = row_store_type;
        config.need_column_checksums = options.need_column_checksums;
        config.minimum_rows = to_size(options.minimum_rows)?;
        let mut writer = BlockWriter::new(config)?;
        writer.configure_storage_limit(
            to_size(options.micro_block_size)?,
            to_size(options.macro_block_size)?,
            to_size(options.minimum_data_limit)?,
            to_size(options.expand_percent)?,
            options.encoding_granularity,
        )?;
        Ok(WriterCodec::Pax(writer))
    })();
    match result {
        Ok(codec) => {
            writer.codec = Some(codec);
            ffi::Code::Ok
        }
        Err(error) => {
            writer.codec = None;
            code(error)
        }
    }
}

unsafe fn append_row(
    writer: &mut Writer,
    cells: &[ffi::InputCell],
    options: ffi::AppendOptions,
    hasher: *const ffi::RowkeyHasher,
) -> ffi::AppendResult {
    match writer.codec.as_mut() {
        Some(WriterCodec::Flat(writer)) => append_flat_row(writer, cells, options, hasher.as_ref()),
        Some(WriterCodec::Pax(writer)) => append_pax_row(writer, cells, options.block_size_upper_bound),
        None => ffi::AppendResult {
            code: ffi::Code::InvalidArgument,
            accepted_rows: 0,
            is_full: false,
            hash_error: 0,
        },
    }
}

unsafe fn append_pax_row(
    writer: &mut BlockWriter,
    cells: &[ffi::InputCell],
    block_size_upper_bound: u64,
) -> ffi::AppendResult {
    let result = (|| {
        writer.set_block_size_upper_bound(
            usize::try_from(block_size_upper_bound).map_err(|_| Error::SizeOverflow)?,
        );
        let mut row = Vec::new();
        row.try_reserve_exact(cells.len())
            .map_err(|_| Error::SizeOverflow)?;
        for cell in cells {
            let bytes = || {
                if cell.length > 0 && cell.pointer == 0 {
                    return Err(Error::InvalidArgument);
                }
                Ok(if cell.length == 0 {
                    &[][..]
                } else {
                    std::slice::from_raw_parts(cell.pointer as *const u8, cell.length as usize)
                })
            };
            row.push(match cell.kind {
                ffi::InputKind::Bytes => BorrowedDatum::Bytes(bytes()?),
                ffi::InputKind::Null => BorrowedDatum::Null,
                ffi::InputKind::Nop => BorrowedDatum::Nop,
                _ => return Err(Error::InvalidArgument),
            });
        }
        writer.append_borrowed_row(&row)
    })();
    match result {
        Ok(outcome) => ffi::AppendResult {
            code: ffi::Code::Ok,
            accepted_rows: outcome.accepted_rows,
            is_full: outcome.is_full,
            hash_error: 0,
        },
        Err(error) => ffi::AppendResult {
            code: code(error),
            accepted_rows: writer.row_count(),
            is_full: false,
            hash_error: 0,
        },
    }
}

unsafe fn append_flat_row(
    writer: &mut FlatWriter,
    cells: &[ffi::InputCell],
    options: ffi::AppendOptions,
    hasher: Option<&ffi::RowkeyHasher>,
) -> ffi::AppendResult {
    let mut hash_error = 0;
    let result = (|| {
        let mut datums = smallvec::SmallVec::<[FlatDatum<'_>; 16]>::new();
        datums
            .try_reserve_exact(cells.len())
            .map_err(|_| Error::SizeOverflow)?;
        for cell in cells {
            let bytes = || {
                if cell.length > 0 && cell.pointer == 0 {
                    return Err(Error::InvalidArgument);
                }
                Ok(if cell.length == 0 {
                    &[][..]
                } else {
                    std::slice::from_raw_parts(cell.pointer as *const u8, cell.length as usize)
                })
            };
            let datum = match cell.kind {
                ffi::InputKind::Bytes => FlatDatum::Bytes(bytes()?),
                ffi::InputKind::Null => FlatDatum::Null,
                ffi::InputKind::Nop => FlatDatum::Nop,
                ffi::InputKind::Outrow => FlatDatum::Outrow(bytes()?),
                _ => return Err(Error::InvalidArgument),
            };
            datums.push(datum);
        }
        writer.append_row(
            &datums,
            FlatRowInfo {
                row_flag: options.row_meta.row_flag,
                multi_version_flag: options.row_meta.multi_version_flag,
                rowkey_column_count: options.rowkey_column_count as usize,
                column_count: cells.len(),
                trans_id: options.row_meta.trans_id,
            },
            crate::FlatAppendOptions {
                block_size_upper_bound: usize::try_from(options.block_size_upper_bound)
                    .map_err(|_| Error::SizeOverflow)?,
                skip_hash_index: options.skip_hash_index,
                ends_rowkey: options.ends_rowkey,
            },
            || {
                let mut value = 0;
                hash_error = hasher.ok_or(Error::InvalidArgument)?.hash(&mut value);
                if hash_error == 0 {
                    Ok(value)
                } else {
                    Err(Error::InvalidArgument)
                }
            },
        )
    })();
    match result {
        Ok(outcome) => ffi::AppendResult {
            code: ffi::Code::Ok,
            accepted_rows: outcome.accepted_rows,
            is_full: outcome.is_full,
            hash_error,
        },
        Err(error) => ffi::AppendResult {
            code: code(error),
            accepted_rows: writer.row_count(),
            is_full: false,
            hash_error,
        },
    }
}

unsafe fn finish_writer<'a>(
    writer: &'a mut Writer,
    options: ffi::FinishOptions,
    column_checksums: &[u64],
) -> ffi::BuildResult<'a> {
    let result = match writer.codec.as_mut() {
        Some(WriterCodec::Flat(writer)) => writer.prepare_record(
            crate::FlatFinishOptions {
                single_version_rows: options.single_version_rows,
                contain_uncommitted_rows: options.contain_uncommitted_rows,
                is_last_row_last_flag: options.is_last_row_last_flag,
                has_string_out_row: options.has_string_out_row,
                all_lob_in_row: options.all_lob_in_row,
                has_min_merged_trans_version: options.has_min_merged_trans_version,
                min_merged_trans_version: options.min_merged_trans_version,
                max_merged_trans_version: options.max_merged_trans_version,
            },
            column_checksums,
        ).map(|record| {
            let header = record.header;
            (record, header.original_length as usize, header.data_length)
        }),
        Some(WriterCodec::Pax(writer)) => (|| {
            let original_size = writer.original_size();
            let encoded_prefix_size = writer.total_header_size()?;
            writer.set_finish_options(options.all_lob_in_row, options.max_merged_trans_version);
            let record = writer.prepare_record(Some(column_checksums))?;
            Block::from_layout(&record.bytes, record.header)?;
            let encoded_body_size = record.bytes.len().checked_sub(encoded_prefix_size)
                .ok_or(Error::InvalidData)?;
            Ok((record, original_size, encoded_body_size))
        })(),
        None => Err(Error::InvalidArgument),
    };
    build_result(&mut writer.pending, result)
}

struct PendingRecord {
    record: Option<format::PendingRecord>,
    sealed: bool,
}

fn build_result(
    target: &mut PendingRecord,
    result: Result<(format::PendingRecord, usize, usize)>,
) -> ffi::BuildResult<'_> {
    match result {
        Ok((record, original_size, encoded_body_size)) => {
            target.sealed = false;
            let pending = std::ptr::from_mut(target);
            let record = target.record.insert(record);
            ffi::BuildResult {
                code: ffi::Code::Ok,
                payload: &record.bytes[record.header.header_size..],
                pending,
                metadata: record_metadata(record.header, record.min_merged_trans_version),
                original_size: original_size as u64,
                encoded_body_size: encoded_body_size as u64,
            }
        }
        Err(error) => ffi::BuildResult {
            code: code(error),
            payload: &[],
            pending: std::ptr::null_mut(),
            metadata: ffi::RecordMetadata::default(),
            original_size: 0,
            encoded_body_size: 0,
        },
    }
}

// An empty slice selects the original payload. An external compressed slice
// must remain alive through the call and cannot alias the writer's record.
unsafe fn seal_record<'a>(
    pending: *mut PendingRecord,
    source: &[u8],
    out: &'a mut [u8],
    stored_payload: &[u8],
) -> ffi::SealedPrefix<'a> {
    let result = if let Some(target) = pending.as_mut() {
        if !source.is_empty() || !out.is_empty() {
            Err(Error::InvalidArgument)
        } else if target.sealed {
            Err(Error::Frozen)
        } else if let Some(record) = target.record.as_mut() {
            let input = (!stored_payload.is_empty()).then_some(stored_payload);
            record.seal(input).map(|header| {
                target.sealed = true;
                (&record.bytes[..header.header_size],
                    record_metadata(header, record.min_merged_trans_version))
            })
        } else {
            Err(Error::InvalidArgument)
        }
    } else {
        format::seal_stored_record_prefix(source, out, stored_payload).and_then(|header| {
            let min_version = header.min_merged_trans_version(out)?;
            Ok((&out[..header.header_size], record_metadata(header, min_version)))
        })
    };
    match result {
        Ok((bytes, metadata)) => ffi::SealedPrefix { code: ffi::Code::Ok, bytes, metadata },
        Err(error) => ffi::SealedPrefix {
            code: code(error),
            bytes: &[],
            metadata: ffi::RecordMetadata::default(),
        },
    }
}

unsafe fn writer_stats(
    writer: *const Writer,
    expand_percent: u64,
    empty_columns: usize,
    column_checksums: bool,
) -> ffi::WriterStatsResult {
    let result = match writer.as_ref().map(|writer| writer.codec.as_ref()) {
        Some(Some(WriterCodec::Flat(writer))) => {
            writer.block_size().and_then(|size| Ok((size, writer.original_size()?)))
        }
        Some(Some(WriterCodec::Pax(writer))) => (|| {
            let expand = usize::try_from(expand_percent).map_err(|_| Error::SizeOverflow)?;
            Ok((writer.estimated_block_size(expand)?, writer.original_size()))
        })(),
        Some(None) => Err(Error::InvalidArgument),
        None => Ok((FlatWriter::empty_block_size(empty_columns, column_checksums).unwrap_or(0), 0)),
    };
    match result {
        Ok((block_size, original_size)) => ffi::WriterStatsResult {
            code: ffi::Code::Ok,
            block_size: block_size as u64,
            original_size: original_size as u64,
        },
        Err(error) => ffi::WriterStatsResult {
            code: code(error),
            block_size: 0,
            original_size: 0,
        },
    }
}

fn code(error: Error) -> ffi::Code {
    match error {
        Error::InvalidArgument => ffi::Code::InvalidArgument,
        Error::InvalidData => ffi::Code::InvalidData,
        Error::ChecksumMismatch => ffi::Code::ChecksumMismatch,
        Error::Unsupported => ffi::Code::Unsupported,
        Error::OutputTooSmall => ffi::Code::OutputTooSmall,
        Error::SizeOverflow => ffi::Code::SizeOverflow,
        Error::Frozen => ffi::Code::Frozen,
    }
}

fn read_record(bytes: &[u8], mode: ffi::RecordReadMode) -> ffi::RecordResult {
    let header = match mode {
        ffi::RecordReadMode::Header => format::read_record_header(bytes),
        ffi::RecordReadMode::CheckedHeader => format::read_record_header(bytes).and_then(|header| {
            header.check_header_checksum(bytes)?;
            Ok(header)
        }),
        ffi::RecordReadMode::StoredRecord => format::check_stored_record(bytes),
        ffi::RecordReadMode::StoredPrefix => format::check_stored_record_prefix(bytes),
        _ => Err(Error::InvalidArgument),
    };
    record_result(header, bytes)
}

fn accumulate_record_column_checksums(prefix: &[u8], sums: &mut [i64]) -> ffi::Code {
    format::accumulate_record_column_checksums(prefix, sums).map_or_else(code, |_| ffi::Code::Ok)
}

fn rewrite_record_column_checksums(
    source_prefix: &[u8],
    column_count: u16,
    checksums: &[u64],
) -> ffi::RewrittenPrefix {
    match format::rewrite_record_column_checksums(source_prefix, column_count, checksums) {
        Ok((bytes, header)) => {
            let record = record_result(Ok(header), &bytes);
            ffi::RewrittenPrefix { code: record.code, bytes, metadata: record.metadata }
        }
        Err(error) => ffi::RewrittenPrefix {
            code: code(error),
            bytes: Vec::new(),
            metadata: ffi::RecordMetadata::default(),
        },
    }
}

fn record_result(result: Result<Header>, bytes: &[u8]) -> ffi::RecordResult {
    let metadata = result.and_then(|header| {
        let min_version = header.min_merged_trans_version(bytes)?;
        Ok(record_metadata(header, min_version))
    });
    match metadata {
        Ok(metadata) => ffi::RecordResult {
            code: ffi::Code::Ok,
            metadata,
        },
        Err(error) => ffi::RecordResult {
            code: code(error),
            metadata: ffi::RecordMetadata::default(),
        },
    }
}

fn record_metadata(header: Header, min_merged_trans_version: i64) -> ffi::RecordMetadata {
    let flat = header.row_store_type == FLAT_ROW_STORE;
    ffi::RecordMetadata {
        header_size: header.header_size as u32,
        stored_size: header.stored_size(),
        expanded_size: header.expanded_size(),
        column_count: header.column_count as u16,
        rowkey_column_count: header.rowkey_column_count as u16,
        row_count: header.row_count as u32,
        row_store_type: header.row_store_type,
        original_length: header.original_length,
        max_merged_trans_version: header.max_merged_trans_version,
        data_length: header.data_length as u32,
        data_zlength: header.data_zlength as u32,
        data_checksum: header.data_checksum,
        has_column_checksum: header.has_column_checksum(),
        has_string_out_row: header.flags & HAS_STRING_OUT_ROW != 0,
        all_lob_in_row: header.flags & ALL_LOB_IN_ROW != 0,
        contains_hash_index: header.flags & CONTAINS_HASH_INDEX != 0,
        has_min_merged_trans_version: header.has_min_merged_trans_version(),
        min_merged_trans_version: if header.has_min_merged_trans_version()
                && !header.has_column_checksum() {
            min_merged_trans_version
        } else {
            0
        },
        single_version_rows: flat && header.opt & SINGLE_VERSION_ROWS != 0,
        contain_uncommitted_rows: flat && header.opt & CONTAIN_UNCOMMITTED_ROWS != 0,
        is_last_row_last_flag: flat && header.opt & IS_LAST_ROW_LAST_FLAG != 0,
    }
}

fn describe_cells(
    block: &[u8],
    projection: crate::Projection<'_>,
) -> (Vec<ffi::CellDesc>, Vec<u8>) {
    let (cells, data) = projection.into_parts();
    let descriptions = cells
        .iter()
        .map(|cell| describe_cell(block, cell))
        .collect();
    (descriptions, data)
}

fn describe_cell(block: &[u8], cell: &crate::read::ProjectionCell<'_>) -> ffi::CellDesc {
    match cell {
        crate::read::ProjectionCell::Borrowed(cell) => match cell {
            Cell::Null => ffi::CellDesc {
                kind: ffi::CellKind::Null,
                obj_type: 0,
                offset: 0,
                length: 0,
                value: 0,
            },
            Cell::Nop => ffi::CellDesc {
                kind: ffi::CellKind::Nop,
                obj_type: 0,
                offset: 0,
                length: 0,
                value: 0,
            },
            Cell::Bytes(bytes) => ffi::CellDesc {
                kind: ffi::CellKind::Borrowed,
                obj_type: 0,
                offset: (bytes.as_ptr() as usize - block.as_ptr() as usize) as u64,
                length: bytes.len() as u32,
                value: 0,
            },
            Cell::Outrow(bytes) => ffi::CellDesc {
                kind: ffi::CellKind::Outrow,
                obj_type: 0,
                offset: (bytes.as_ptr() as usize - block.as_ptr() as usize) as u64,
                length: bytes.len() as u32,
                value: 0,
            },
            Cell::UInt(value) => ffi::CellDesc {
                kind: ffi::CellKind::UInt,
                obj_type: 0,
                offset: 0,
                length: 0,
                value: *value,
            },
        },
        crate::read::ProjectionCell::Decoded { offset, length } => ffi::CellDesc {
            kind: ffi::CellKind::Decoded,
            obj_type: 0,
            offset: *offset as u64,
            length: *length as u32,
            value: 0,
        },
    }
}

fn describe_pax_cells(
    bytes: &[u8],
    block: &Block<'_>,
    projection: crate::Projection<'_>,
    columns: &[u32],
) -> Result<(Vec<ffi::CellDesc>, Vec<u8>)> {
    let (mut cells, data) = describe_cells(bytes, projection);
    for (index, cell) in cells.iter_mut().enumerate() {
        cell.obj_type = block.column_obj_type(columns[index % columns.len()] as usize)?;
    }
    Ok((cells, data))
}

#[derive(Default)]
struct PaxRowProjection {
    columns: smallvec::SmallVec<[(usize, u8); 4]>,
    cells: smallvec::SmallVec<[ffi::CellDesc; 4]>,
    data: Vec<u8>,
    visiting: Vec<usize>,
}

#[derive(Default)]
struct Reader {
    flat_scan: FlatScan,
    layout: Option<PaxLayout>,
    row: PaxRowProjection,
}

impl Reader {
    fn view<'a>(&'a self, block: &'a [u8]) -> Result<Block<'a>> {
        self.layout.as_ref().ok_or(Error::InvalidArgument)?.view(block)
    }
}

fn new_reader() -> Box<Reader> {
    Box::new(Reader::default())
}

impl ffi::ReaderBlock<'_> {
    fn flat_proof(&self) -> Result<&[u32; 7]> {
        self.proof.try_into().map_err(|_| Error::InvalidArgument)
    }
}

unsafe fn bind_reader(
    reader: *mut Reader,
    block: ffi::ReaderBlock<'_>,
    projection: ffi::ReaderProjection<'_>,
) -> ffi::ReaderInfo {
    match block.format {
        ffi::ReaderFormat::Flat => {
            let Ok(layout) = block.flat_proof() else {
                return reader_error(ffi::Code::InvalidArgument);
            };
            if let Some(reader) = reader.as_mut() {
                let status = bind_flat_scan(
                    &mut reader.flat_scan, block.bytes, layout, projection.columns,
                );
                if status != ffi::Code::Ok {
                    return reader_error(status);
                }
            }
            let [_, _, row_count, columns, _, original_length, options] = *layout;
            let row_flags = (options >> 16) as u8;
            ffi::ReaderInfo {
                code: ffi::Code::Ok,
                row_count,
                column_count: columns as u16,
                rowkey_column_count: (columns >> 16) as u16,
                original_length: original_length as i32,
                has_lob_out_row: options & ALL_LOB_IN_ROW as u32 == 0,
                single_version_rows: row_flags & SINGLE_VERSION_ROWS != 0,
                contain_uncommitted_rows: row_flags & CONTAIN_UNCOMMITTED_ROWS != 0,
            }
        }
        ffi::ReaderFormat::Pax => {
            let Some(reader) = reader.as_mut() else {
                return reader_error(ffi::Code::InvalidArgument);
            };
            let info = bind_pax_reader(reader, block.bytes, block.proof);
            if info.code != ffi::Code::Ok {
                return info;
            }
            let status = match projection.kind {
                ffi::ProjectionKind::Bound => ffi::Code::Ok,
                ffi::ProjectionKind::All | ffi::ProjectionKind::Explicit => {
                    set_pax_row_projection(reader, block.bytes, projection)
                }
                _ => ffi::Code::InvalidArgument,
            };
            if status == ffi::Code::Ok { info } else { reader_error(status) }
        }
        _ => reader_error(ffi::Code::InvalidArgument),
    }
}

fn reader_error(status: ffi::Code) -> ffi::ReaderInfo {
    ffi::ReaderInfo {
        code: status,
        row_count: 0,
        column_count: 0,
        rowkey_column_count: 0,
        original_length: 0,
        has_lob_out_row: false,
        single_version_rows: false,
        contain_uncommitted_rows: false,
    }
}

unsafe fn bind_pax_reader(
    reader: &mut Reader,
    block: &[u8],
    admitted: &[u32],
) -> ffi::ReaderInfo {
    let previous = reader.layout.take();
    reader.row.columns.clear();
    reader.row.cells.clear();
    reader.row.data.clear();
    let layout = match admitted {
        [] => PaxLayout::new(block),
        &[header_size, row_data_offset, row_count, columns, row_content_len, original_length, options] => {
            let kind = ((options >> 24) & 0x3) as u8;
            if !matches!(kind, format::ENCODING_ROW_STORE | format::SELECTIVE_ENCODING_ROW_STORE) {
                return pax_reader_result(Err(Error::InvalidArgument));
            }
            let header_size = header_size as usize;
            let data_length = block.len().saturating_sub(header_size);
            let flags = if options >> 26 & 1 != 0 { ALL_LOB_IN_ROW } else { 0 };
            let header = Header {
                header_size,
                column_count: columns as u16 as usize,
                rowkey_column_count: (columns >> 16) as usize,
                flags,
                row_count: row_count as usize,
                row_store_type: kind,
                opt: (options >> 16) as u8,
                var_column_count: options as u16 as usize,
                row_data_offset: row_data_offset as usize,
                original_length: original_length as i32,
                max_merged_trans_version: 0,
                data_length,
                data_zlength: data_length,
                data_checksum: 0,
            };
            let columns = previous.map_or_else(Vec::new, PaxLayout::into_columns);
            PaxLayout::from_admitted(block, header, row_content_len as usize, columns)
        }
        _ => Err(Error::InvalidArgument),
    };
    let result = pax_reader_result(
        layout.as_ref().map(|layout| layout.header).map_err(|error| *error),
    );
    reader.layout = layout.ok();
    result
}

fn pax_reader_result(header: Result<Header>) -> ffi::ReaderInfo {
    match header {
        Ok(header) => ffi::ReaderInfo {
            code: ffi::Code::Ok,
            row_count: header.row_count as u32,
            column_count: header.column_count as u16,
            rowkey_column_count: header.rowkey_column_count as u16,
            original_length: header.original_length,
            has_lob_out_row: header.flags & ALL_LOB_IN_ROW == 0,
            single_version_rows: false,
            contain_uncommitted_rows: false,
        },
        Err(error) => reader_error(code(error)),
    }
}

fn set_pax_row_projection(
    reader: &mut Reader,
    block: &[u8],
    request: ffi::ReaderProjection<'_>,
) -> ffi::Code {
    let result = (|| {
        let layout = reader.layout.as_ref().ok_or(Error::InvalidArgument)?;
        let parsed = layout.view(block)?;
        let projection = &mut reader.row.columns;
        projection.clear();
        let column_count = layout.header.column_count;
        let all = request.kind == ffi::ProjectionKind::All;
        let requested = if all { column_count } else { request.columns.len() };
        projection.try_reserve_exact(requested).map_err(|_| Error::SizeOverflow)?;
        let mut push_column = |column| -> Result<()> {
            if column < column_count {
                projection.push((column, parsed.column_obj_type(column)?));
            }
            Ok(())
        };
        if all {
            (0..column_count).try_for_each(&mut push_column)?;
        } else {
            request.columns.iter().map(|&column| column as usize).try_for_each(push_column)?;
        }
        reader.row.cells.clear();
        reader.row.cells.try_reserve_exact(projection.len()).map_err(|_| Error::SizeOverflow)?;
        Ok(())
    })();
    match result {
        Ok(()) => ffi::Code::Ok,
        Err(error) => {
            reader.row.columns.clear();
            code(error)
        }
    }
}

unsafe fn read_row<'a>(
    reader: *mut Reader,
    block: ffi::ReaderBlock<'_>,
    row: u32,
    projection: ffi::ReaderProjection<'_>,
    flat_output: &'a mut [ffi::FlatCellDesc],
) -> ffi::RowResult<'a> {
    match block.format {
        ffi::ReaderFormat::Flat if projection.kind == ffi::ProjectionKind::Bound => {
            match reader.as_mut() {
                Some(reader) => project_flat_scan_row(&mut reader.flat_scan, block.bytes, row),
                None => row_error(ffi::Code::InvalidArgument),
            }
        }
        ffi::ReaderFormat::Flat if projection.kind == ffi::ProjectionKind::Explicit => {
            let result = block.flat_proof().and_then(|layout| {
                project_flat_row(block.bytes, layout, row, projection.columns, flat_output)
            });
            match result {
                Ok(info) => ffi::RowResult {
                    code: ffi::Code::Ok,
                    meta: flat_row_meta(info),
                    flat_cells: flat_output,
                    cells: &[],
                    data: &[],
                },
                Err(error) => row_error(code(error)),
            }
        }
        ffi::ReaderFormat::Pax => {
            let Some(reader) = reader.as_mut() else {
                return row_error(ffi::Code::InvalidArgument);
            };
            if projection.kind != ffi::ProjectionKind::Bound {
                let status = set_pax_row_projection(reader, block.bytes, projection);
                if status != ffi::Code::Ok {
                    return row_error(status);
                }
            }
            project_pax_row(reader, block.bytes, row)
        }
        _ => row_error(ffi::Code::InvalidArgument),
    }
}

fn row_error(status: ffi::Code) -> ffi::RowResult<'static> {
    ffi::RowResult {
        code: status,
        meta: ffi::FlatRowMeta::default(),
        flat_cells: &[],
        cells: &[],
        data: &[],
    }
}

// C++ must consume the scratch slices before calling this again or dropping the reader.
unsafe fn project_pax_row<'a>(
    reader: &'a mut Reader,
    block: &[u8],
    row_id: u32,
) -> ffi::RowResult<'a> {
    let scratch = &mut reader.row;
    scratch.cells.clear();
    scratch.data.clear();
    let result = (|| {
        let parsed = reader.layout.as_ref().ok_or(Error::InvalidArgument)?.view(block)?;
        let row = parsed.row(row_id as usize)?;
        for &(column, obj_type) in &scratch.columns {
            let projected = parsed.project_cell_with_scratch(
                row, column, &mut scratch.data, &mut scratch.visiting,
            )?;
            let mut cell = describe_cell(block, &projected);
            cell.obj_type = obj_type;
            scratch.cells.push(cell);
        }
        Ok(())
    })();
    match result {
        Ok(()) => ffi::RowResult {
            code: ffi::Code::Ok,
            meta: ffi::FlatRowMeta::default(),
            flat_cells: &[],
            cells: &scratch.cells,
            data: &scratch.data,
        },
        Err(error) => row_error(code(error)),
    }
}

unsafe fn read_batch(
    reader: *const Reader,
    block: ffi::ReaderBlock<'_>,
    rows: &[u32],
    columns: &[u32],
) -> ffi::BatchResult {
    let mut batch = ffi::BatchResult {
        code: ffi::Code::Ok,
        cells: Vec::new(),
        data: Vec::new(),
        flat_cells: Vec::new(),
        row_meta: Vec::new(),
    };
    let result = match block.format {
        ffi::ReaderFormat::Flat => block.flat_proof().and_then(|layout| {
            let (cells, meta) = project_flat_block(block.bytes, layout, rows, columns)?;
            batch.flat_cells = cells;
            batch.row_meta = meta;
            Ok(())
        }),
        ffi::ReaderFormat::Pax => (|| {
            let reader = reader.as_ref().ok_or(Error::InvalidArgument)?;
            let parsed = reader.view(block.bytes)?;
            let projection = parsed.project(rows, columns)?;
            (batch.cells, batch.data) = describe_pax_cells(block.bytes, &parsed, projection, columns)?;
            Ok(())
        })(),
        _ => Err(Error::InvalidArgument),
    };
    if let Err(error) = result {
        batch.code = code(error);
    }
    batch
}

fn count_non_null(
    reader: &Reader,
    block: &[u8],
    rows: &[u32],
    column: u32,
) -> ffi::CountResult {
    match reader.view(block).and_then(|parsed| parsed.count_non_null(rows, column as usize)) {
        Ok(count) => ffi::CountResult {
            code: ffi::Code::Ok,
            count: count as u64,
        },
        Err(error) => ffi::CountResult {
            code: code(error),
            count: 0,
        },
    }
}

fn flat_row_meta(info: FlatRowInfo) -> ffi::FlatRowMeta {
    ffi::FlatRowMeta {
        row_flag: info.row_flag,
        multi_version_flag: info.multi_version_flag,
        trans_id: info.trans_id,
    }
}

unsafe fn admit_expanded_layout(block: &[u8], origin: ffi::ExpandedOrigin) -> ffi::LayoutAdmission {
    let result = (|| {
        let header = format::read_record_header(block)?;
        let source = match origin {
            ffi::ExpandedOrigin::Unchecked => format::ExpandedSource::Unchecked,
            ffi::ExpandedOrigin::CheckedStorage => format::ExpandedSource::CheckedStorage,
            _ => return Err(Error::InvalidArgument),
        };
        let (tail, options) = if header.row_store_type == FLAT_ROW_STORE {
            FlatBlock::open_expanded(block, header, source)?;
            let options = (header.flags & ALL_LOB_IN_ROW) as u32 | (header.opt as u32) << 16;
            (header.hash_index_size() as u32, options)
        } else {
            let parsed = Block::open_expanded(block, header, source)?;
            let options = (header.var_column_count as u32)
                | (header.opt as u32) << 16
                | (header.row_store_type as u32) << 24
                | u32::from(header.flags & ALL_LOB_IN_ROW != 0) << 26;
            (parsed.row_content_len as u32, options)
        };
        Ok((header.row_store_type, [
            header.header_size as u32,
            header.row_data_offset as u32,
            header.row_count as u32,
            header.column_count as u32 | (header.rowkey_column_count as u32) << 16,
            tail,
            header.original_length as u32,
            options,
        ]))
    })();
    match result {
        Ok((row_store_type, layout)) => ffi::LayoutAdmission { code: ffi::Code::Ok, row_store_type, layout },
        Err(error) => ffi::LayoutAdmission {
            code: code(error),
            row_store_type: u8::MAX,
            layout: [0; 7],
        },
    }
}

// Admissions and cache copies associate this geometry with the same pinned
// immutable bytes. Caller-supplied row and column indexes remain untrusted.
impl From<&[u32; 7]> for crate::flat::FlatLayout {
    fn from(layout: &[u32; 7]) -> Self {
        let [header_size, row_data_offset, row_count, columns, hash_index_size, _, _] = *layout;
        Self {
            header_size: header_size as usize,
            row_data_offset: row_data_offset as usize,
            row_count: row_count as usize,
            column_count: columns as u16 as usize,
            rowkey_column_count: (columns >> 16) as usize,
            hash_index_size: hash_index_size as u16,
        }
    }
}

#[derive(Default)]
pub struct FlatScan {
    layout: Option<crate::flat::FlatLayout>,
    address: usize,
    size: usize,
    columns: Vec<u32>,
    cells: Vec<ffi::FlatCellDesc>,
}

unsafe fn bind_flat_scan(
    scan: &mut FlatScan, block: &[u8], layout: &[u32; 7], projection: &[i32],
) -> ffi::Code {
    scan.layout = None;
    scan.columns.clear();
    let result = (|| {
        scan.columns
            .try_reserve_exact(projection.len())
            .map_err(|_| Error::SizeOverflow)?;
        scan.cells
            .try_reserve_exact(projection.len().saturating_sub(scan.cells.len()))
            .map_err(|_| Error::SizeOverflow)?;
        scan.cells.resize_with(projection.len(), || describe_flat_cell(block, Cell::Nop));
        scan.columns.extend(projection.iter().map(|&column| column as u32));
        scan.address = block.as_ptr() as usize;
        scan.size = block.len();
        scan.layout = Some(layout.into());
        Ok(())
    })();
    match result {
        Ok(()) => ffi::Code::Ok,
        Err(error) => code(error),
    }
}

// C++ consumes the scratch and keeps the same validated block pinned
// until the returned descriptors are materialized.
unsafe fn project_flat_scan_row<'a>(
    scan: &'a mut FlatScan,
    block: &[u8],
    row: u32,
) -> ffi::RowResult<'a> {
    let result = (|| {
        if block.as_ptr() as usize != scan.address || block.len() != scan.size {
            return Err(Error::InvalidArgument);
        }
        let layout = scan.layout.ok_or(Error::InvalidArgument)?;
        let parsed = FlatBlock::from_pinned_layout(block, layout);
        let mut slots = scan.cells.iter_mut();
        let mut too_many_cells = false;
        let info = parsed.project_row(row as usize, &scan.columns, |cell| {
            if let Some(slot) = slots.next() {
                *slot = describe_flat_cell(block, cell);
            } else {
                too_many_cells = true;
            }
        })?;
        if too_many_cells || slots.len() != 0 {
            return Err(Error::InvalidData);
        }
        Ok(info)
    })();
    match result {
        Ok(info) => ffi::RowResult {
            code: ffi::Code::Ok,
            meta: flat_row_meta(info),
            flat_cells: &scan.cells,
            cells: &[],
            data: &[],
        },
        Err(error) => row_error(code(error)),
    }
}

fn describe_flat_cell(block: &[u8], cell: Cell<'_>) -> ffi::FlatCellDesc {
    let (kind, offset_or_value, length) = match cell {
        Cell::Null => (ffi::CellKind::Null, 0, 0),
        Cell::Nop => (ffi::CellKind::Nop, 0, 0),
        Cell::UInt(value) => (ffi::CellKind::UInt, value, 0),
        Cell::Bytes(bytes) | Cell::Outrow(bytes) => (
            if matches!(cell, Cell::Outrow(_)) { ffi::CellKind::Outrow } else { ffi::CellKind::Borrowed },
            (bytes.as_ptr() as usize - block.as_ptr() as usize) as u64,
            bytes.len() as u32,
        ),
    };
    ffi::FlatCellDesc { offset_or_value, length, kind }
}

unsafe fn project_flat_block(
    block: &[u8], layout: &[u32; 7], rows: &[u32], columns: &[u32],
) -> Result<(Vec<ffi::FlatCellDesc>, Vec<ffi::FlatRowMeta>)> {
    let parsed = FlatBlock::from_pinned_layout(block, layout.into());
    let cell_count = rows.len().checked_mul(columns.len()).ok_or(Error::SizeOverflow)?;
    let mut cells = Vec::new();
    let mut row_meta = Vec::new();
    cells.try_reserve_exact(cell_count).map_err(|_| Error::SizeOverflow)?;
    row_meta.try_reserve_exact(rows.len()).map_err(|_| Error::SizeOverflow)?;
    for &row in rows {
        let info = parsed.project_row(row as usize, columns, |cell| {
            cells.push(describe_flat_cell(block, cell));
        })?;
        row_meta.push(flat_row_meta(info));
    }
    Ok((cells, row_meta))
}

unsafe fn project_flat_row(
    block: &[u8],
    layout: &[u32; 7],
    row: u32,
    columns: &[i32],
    cells: &mut [ffi::FlatCellDesc],
) -> Result<FlatRowInfo> {
    if columns.len() != cells.len() {
        return Err(Error::InvalidArgument);
    }
    let parsed = FlatBlock::from_pinned_layout(block, layout.into());
    if columns.is_empty() {
        return parsed.row_info(row as usize);
    }
    let mut cells = cells.iter_mut();
    parsed.project_row_columns(
        row as usize,
        columns,
        |&column| column as u32 as usize,
        |cell| {
            if let Some(slot) = cells.next() {
                *slot = describe_flat_cell(block, cell);
            }
        },
    )
}

fn locate_result(result: Result<crate::RowkeyBound>) -> ffi::LocateResult {
    match result {
        Ok(bound) => ffi::LocateResult {
            code: ffi::Code::Ok,
            compare_error: 0,
            ordering: 0,
            row: bound.row as u32,
            equal: bound.equal,
            multi_version_flag: 0,
        },
        Err(error) => ffi::LocateResult {
            code: code(error),
            compare_error: 0,
            ordering: 0,
            row: u32::MAX,
            equal: false,
            multi_version_flag: 0,
        },
    }
}

enum LocateError {
    Block(Error),
    Compare(i32),
}

impl From<Error> for LocateError {
    fn from(error: Error) -> Self {
        Self::Block(error)
    }
}

#[allow(clippy::too_many_arguments)]
unsafe fn locate_rowkey(
    reader: *const Reader,
    block: ffi::ReaderBlock<'_>,
    column_count: u32,
    search: ffi::RowkeySearch,
    range_start: u32,
    range_end: u32,
    comparator: &ffi::RowkeyComparator,
    hasher: *const ffi::RowkeyHasher,
) -> ffi::LocateResult {
    match block.format {
        ffi::ReaderFormat::Flat => match block.flat_proof() {
            Ok(proof) => {
                let range = match RowRange::new(range_start as usize, range_end as usize) {
                    Ok(range) => range,
                    Err(error) => return locate_result(Err(error)),
                };
                locate_flat_rowkey_by(
                    block.bytes, proof, column_count, search, range, comparator, hasher.as_ref(),
                )
            }
            Err(error) => locate_result(Err(error)),
        },
        ffi::ReaderFormat::Pax => {
            let Some(reader) = reader.as_ref() else {
                return locate_result(Err(Error::InvalidArgument));
            };
            match search {
                ffi::RowkeySearch::LowerBound | ffi::RowkeySearch::UpperBound => locate_pax_rowkey_by(
                    reader, block.bytes, column_count, search == ffi::RowkeySearch::LowerBound,
                    range_start, range_end, comparator,
                ),
                _ => locate_result(Err(Error::InvalidArgument)),
            }
        }
        _ => locate_result(Err(Error::InvalidArgument)),
    }
}

unsafe fn locate_flat_rowkey_by(
    block: &[u8],
    layout: &[u32; 7],
    column_count: u32,
    search: ffi::RowkeySearch,
    range: RowRange,
    comparator: &ffi::RowkeyComparator,
    hasher: Option<&ffi::RowkeyHasher>,
) -> ffi::LocateResult {
    let result = (|| {
        let column_count = column_count as usize;
        let layout = crate::flat::FlatLayout::from(layout);
        let parsed = FlatBlock::from_pinned_layout(block, layout);
        let exact = search == ffi::RowkeySearch::Exact;
        parsed.check_rowkey_range(column_count, range)?;
        let bucket = if exact && layout.hash_index_size != 0 {
            let mut hash = 0;
            let status = hasher.ok_or(Error::InvalidArgument)?.hash(&mut hash);
            if status != 0 {
                return Err(LocateError::Compare(status));
            }
            match parsed.hash_bucket(hash)? {
                crate::hash_index::Bucket::Vacant => return Ok(locate_result(Ok(crate::RowkeyBound {
                    row: range.end,
                    equal: false,
                }))),
                crate::hash_index::Bucket::Row(row) => Some(row as usize),
                crate::hash_index::Bucket::Collision => None,
            }
        } else {
            None
        };
        let mut cells = smallvec::SmallVec::<[ffi::CellDesc; 4]>::new();
        cells
            .try_reserve_exact(column_count)
            .map_err(|_| Error::SizeOverflow)?;
        let mut compare = |row| {
            cells.clear();
            parsed.project_rowkey(row, column_count, |cell| {
                cells.push(describe_cell(block, &crate::read::ProjectionCell::Borrowed(cell)));
            })?;
            run_rowkey_comparison(comparator, &cells, &[])
        };
        let bound = match search {
            ffi::RowkeySearch::Compare => {
                let ordering = compare(range.start)?;
                return Ok(ffi::LocateResult {
                    code: ffi::Code::Ok,
                    compare_error: 0,
                    ordering: ordering as i32,
                    row: range.start as u32,
                    equal: ordering.is_eq(),
                    multi_version_flag: 0,
                });
            }
            ffi::RowkeySearch::Exact if bucket.is_some() => {
                let row = bucket.unwrap();
                if row >= range.start && row < range.end && compare(row)?.is_eq() {
                    crate::RowkeyBound { row, equal: true }
                } else {
                    crate::RowkeyBound { row: range.end, equal: false }
                }
            }
            ffi::RowkeySearch::Exact => crate::rowkey::search_bound(true, range, compare)?,
            ffi::RowkeySearch::EqualRunEnd => crate::RowkeyBound {
                row: crate::rowkey::search_equal_run_end(range, compare)?,
                equal: false,
            },
            ffi::RowkeySearch::LowerBound | ffi::RowkeySearch::UpperBound => {
                crate::rowkey::search_bound(search == ffi::RowkeySearch::LowerBound, range, compare)?
            }
            _ => return Err(Error::InvalidArgument.into()),
        };
        let mut result = locate_result(Ok(bound));
        if exact && bucket.is_none() && bound.equal {
            result.multi_version_flag = parsed.row_info(bound.row)?.multi_version_flag;
        }
        Ok(result)
    })();
    rowkey_result(result)
}

fn locate_pax_rowkey_by(
    reader: &Reader,
    block: &[u8],
    column_count: u32,
    lower_bound: bool,
    range_start: u32,
    range_end: u32,
    comparator: &ffi::RowkeyComparator,
) -> ffi::LocateResult {
    let result = (|| {
        let range = RowRange::new(range_start as usize, range_end as usize)?;
        let encoded = reader.view(block)?;
        let mut cells = smallvec::SmallVec::<[ffi::CellDesc; 4]>::new();
        let bound = encoded.find_rowkey_bound_by(column_count as usize, lower_bound, range, |key| {
            cells.clear();
            cells
                .try_reserve_exact(key.len())
                .map_err(|_| Error::SizeOverflow)?;
            for (column, cell) in key.cells.iter().enumerate() {
                let mut cell = describe_cell(block, cell);
                cell.obj_type = encoded.column_obj_type(column)?;
                cells.push(cell);
            }
            run_rowkey_comparison(comparator, &cells, &key.decoded)
        })?;
        Ok(locate_result(Ok(bound)))
    })();
    rowkey_result(result)
}

fn rowkey_result(result: core::result::Result<ffi::LocateResult, LocateError>) -> ffi::LocateResult {
    match result {
        Ok(result) => result,
        Err(LocateError::Block(error)) => locate_result(Err(error)),
        Err(LocateError::Compare(compare_error)) => ffi::LocateResult {
            code: ffi::Code::Ok,
            compare_error,
            ordering: 0,
            row: u32::MAX,
            equal: false,
            multi_version_flag: 0,
        },
    }
}

fn run_rowkey_comparison(
    comparator: &ffi::RowkeyComparator,
    cells: &[ffi::CellDesc],
    decoded: &[u8],
) -> core::result::Result<core::cmp::Ordering, LocateError> {
    let mut ordering = 0;
    let ret = comparator.run(cells, decoded, &mut ordering);
    if ret == 0 {
        Ok(ordering.cmp(&0))
    } else {
        Err(LocateError::Compare(ret))
    }
}
