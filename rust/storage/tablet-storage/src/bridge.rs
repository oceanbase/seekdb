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

use std::ops::Bound;
use std::pin::Pin;
use std::io::{self, BufWriter, Read, Write};
use std::num::{NonZeroU64, NonZeroUsize};
use std::sync::Arc;
use std::time::{Duration, Instant};
use transaction::{
    EngineHandle, ScanRange, SnapshotHandle, StatementHandle, TabletId, TransactionHandle,
    VisibleVersion, WriteBranchHandle,
};

use crate::{BackfillBuild, BackfillSource, Error, TabletStore, VisibleRow};

#[cxx::bridge(namespace = "oceanbase::storage::tablet_storage_rs")]
mod ffi {
    struct BackfillSource {
        snapshot: u64,
        version: u64,
        execution: u64,
    }

    enum StorageCode {
        Ok,
        NotRegistered,
        StaleRoot,
        Invalid,
        Unsupported,
        Corrupt,
        Limit,
        Busy,
        Io,
        Transaction,
        TimedOut,
    }

    struct PublicationCoverage {
        tablet: u64,
        from_exclusive: u64,
        through: u64,
        replay_lsn: u64,
    }

    struct CoverageTable {
        tablet: u64,
        committed_upper: i64,
        certified_through: u64,
        major: bool,
        start: u64,
        end: u64,
    }

    struct MinorTable {
        tablet: u64,
        committed_upper: i64,
        certified_through: u64,
        end_valid: bool,
        end_scn: u64,
        has_pending: bool,
    }

    struct MinorReadBase {
        tablet: u64,
        data_version: i64,
        last_scn_valid: bool,
        last_scn: u64,
        compare_commit_version: bool,
        is_major: bool,
        base_tablet: u64,
        base_coverage: u64,
        published_through: u64,
    }

    enum MergeTableKind {
        Major,
        Minor,
        Other,
    }

    struct MergeTable {
        kind: MergeTableKind,
        snapshot: i64,
        physical_upper: i64,
        committed_upper: i64,
        transaction_upper: i64,
        has_pending: bool,
    }

    struct PinnedMergeRead {
        major_snapshot: u64,
        major_physical_upper: u64,
        publication_from: u64,
        publication_through: u64,
        coverage_eligible: bool,
        filters_truncated_rows: bool,
        has_pending: bool,
    }

    struct OverlayVersion {
        own_write: bool,
        version: u64,
        is_delta: bool,
        base_version: u64,
        base_sequence: u64,
    }

    #[derive(Default)]
    struct MergeHistory {
        major_snapshot: u64,
        major_upper: u64,
        physical_upper: u64,
        certified_from: u64,
        certified_through: u64,
        probe_eligible: bool,
        simple_base: bool,
        filters_truncated_rows: bool,
    }

    struct ProbedMinorRow {
        version: u64,
        sequence: u64,
        deleted: bool,
        resolved_pending: bool,
    }

    enum MergeChoice {
        Physical,
        Overlay,
        ProbeMinor,
        Invalid,
        Unsupported,
    }

    struct MergePlan {
        choice: MergeChoice,
        history: MergeHistory,
    }

    enum IndexRangeEnd {
        Data,
        RawIndex,
        CachedIndex,
    }

    enum IndexRangeCode {
        Ok,
        Beyond,
        Invalid,
        ProbeFailed,
    }

    struct IndexRangeInput {
        rows: i64,
        left_bounded: bool,
        right_bounded: bool,
        left_inclusive: bool,
        right_inclusive: bool,
        precise_end: bool,
        end_rule: IndexRangeEnd,
    }

    struct IndexStartProbe {
        index: i64,
        equal: bool,
        right_floor: i64,
        right_ceiling: i64,
    }

    struct IndexEndProbe {
        index: i64,
        equal: bool,
    }

    struct IndexRangeResult {
        code: IndexRangeCode,
        probe_error: i32,
        begin: i64,
        end: i64,
    }

    enum BoundKind {
        Unbounded,
        Included,
        Excluded,
    }

    enum ScanScope {
        All,
        Base,
        Incremental,
    }

    #[derive(Clone, Copy)]
    struct Status {
        storage: StorageCode,
        transaction: Code,
    }

    struct Root {
        status: Status,
        through: u64,
        replay_lsn: u64,
        backfill: bool,
    }

    struct SequenceReservation {
        status: Status,
        start: u64,
        end_exclusive: u64,
    }

    struct InsertResult {
        status: Status,
        duplicate_row: usize,
        applied_rows: usize,
    }

    struct ByteRange {
        offset: usize,
        len: usize,
    }

    enum FrozenRowAction {
        Insert,
        Update,
        Delete,
        DeleteWithoutCount,
    }

    struct FrozenSstableRow {
        key: ByteRange,
        payload: ByteRange,
        shadow: ByteRange,
        physical_version: i64,
        physical_sequence: i64,
        transaction: i64,
        action: FrozenRowAction,
        first: bool,
        last: bool,
        sparse: bool,
        emit_shadow: bool,
        needs_predecessor: bool,
        shadow_needs_predecessor: bool,
    }

    struct FrozenPredecessorRead {
        version: u64,
        indices: ByteRange,
    }

    struct FrozenSstablePage {
        code: Code,
        rows: Vec<FrozenSstableRow>,
        bytes: Vec<u8>,
        predecessors: Vec<FrozenPredecessorRead>,
        indices: Vec<usize>,
    }

    struct Row {
        found: bool,
        own_write: bool,
        version: u64,
        key: ByteRange,
        value: ByteRange,
    }

    struct Rows {
        status: Status,
        rows: Vec<Row>,
        bytes: Vec<u8>,
    }

    struct ScanEstimate {
        status: Status,
        bytes: u64,
        split_rows: Vec<ByteRange>,
        row_bytes: Vec<u8>,
        task_ends: Vec<usize>,
    }

    struct RangeRowCount {
        status: Status,
        rows: usize,
        complete: bool,
    }

    struct ScanBounds {
        lower_kind: BoundKind,
        lower: ByteRange,
        upper_kind: BoundKind,
        upper: ByteRange,
    }

    struct FlushResult {
        status: Status,
        through: u64,
        published_through: u64,
    }

    struct MajorSumResult {
        status: Status,
        version: u64,
        sum: f64,
    }

    struct VerificationColumn {
        id: u32,
        default_is_null: bool,
        default_bytes: ByteRange,
    }

    struct VerificationResult {
        status: Status,
        complete: bool,
        data_rows: u64,
        index_rows: u64,
        data_hash: u64,
        index_hash: u64,
    }

    unsafe extern "C++" {
        include!("rust/transaction.h");
        include!("rust/storage/tablet-storage/include/index_range_reader.h");
        include!("rust/storage/tablet-storage/include/tablet_image_stream.h");
        type ITabletImageWriter;
        fn write_image_bytes(self: Pin<&mut ITabletImageWriter>, bytes: &[u8]) -> bool;
        type ITabletImageReader;
        fn read_image_bytes(self: Pin<&mut ITabletImageReader>, bytes: &mut [u8]) -> i64;
        type IIndexRangeReader;
        fn seek_start(self: Pin<&mut IIndexRangeReader>, result: &mut IndexStartProbe) -> i32;
        fn seek_end(
            self: Pin<&mut IIndexRangeReader>,
            begin: i64,
            lower_bound: bool,
            result: &mut IndexEndProbe,
        ) -> i32;
        #[namespace = "oceanbase::transaction::transaction_rs"]
        type Code = transaction::BridgeCode;
        #[namespace = "oceanbase::transaction::transaction_rs"]
        type EngineHandle = transaction::EngineHandle;
        #[namespace = "oceanbase::transaction::transaction_rs"]
        type RecoveryHandle = transaction::RecoveryHandle;
        #[namespace = "oceanbase::transaction::transaction_rs"]
        type StorageCommitHandle = transaction::StorageCommitHandle;
        #[namespace = "oceanbase::transaction::transaction_rs"]
        type SnapshotHandle = transaction::SnapshotHandle;
        #[namespace = "oceanbase::transaction::transaction_rs"]
        type TransactionHandle = transaction::TransactionHandle;
        #[namespace = "oceanbase::transaction::transaction_rs"]
        type StatementHandle = transaction::StatementHandle;
        #[namespace = "oceanbase::transaction::transaction_rs"]
        type WriteBranchHandle = transaction::WriteBranchHandle;
        #[namespace = "oceanbase::transaction::transaction_rs"]
        type Write = transaction::BridgeWrite;
        #[namespace = "oceanbase::transaction::transaction_rs"]
        type WriteTarget = transaction::BridgeWriteTarget;
        #[namespace = "oceanbase::transaction::transaction_rs"]
        type FrozenTabletHandle = transaction::FrozenTabletHandle;
    }

    extern "Rust" {
        fn next_frozen_sstable_page(
            frozen: &mut FrozenTabletHandle,
            max_rows: usize,
            target_bytes: usize,
        ) -> FrozenSstablePage;
        fn plan_tablet_row_merge(
            change: &OverlayVersion,
            read: PinnedMergeRead,
            tables: &[MergeTable],
            has_physical_key: bool,
        ) -> MergePlan;
        fn finish_tablet_row_merge(
            change: &OverlayVersion,
            history: &MergeHistory,
            minor: ProbedMinorRow,
        ) -> MergeChoice;
        fn certify_tablet_read(coverage: PublicationCoverage, tables: &[CoverageTable]) -> bool;
        fn extends_tablet_publication(
            previous: PublicationCoverage,
            next: PublicationCoverage,
            physical_start: u64,
            physical_end: u64,
        ) -> bool;
        fn first_read_minor(base: MinorReadBase, minors: &[MinorTable]) -> usize;
        fn minor_extends_major(
            minor_tablet: u64,
            minor_through: u64,
            is_major: bool,
            base_tablet: u64,
            base_through: u64,
        ) -> bool;
        fn locate_index_range(
            range: IndexRangeInput,
            reader: Pin<&mut IIndexRangeReader>,
        ) -> IndexRangeResult;
        type StoreHandle;
        type TabletImageHandle;
        type VerificationHandle;
        type ReadHandle;
        type BlockSampleHandle;
        type BackfillBuildHandle;

        fn open_tablet_store(directory: &str) -> Box<StoreHandle>;
        fn open_status(self: &StoreHandle) -> Status;
        fn check_empty(self: &StoreHandle) -> Status;
        fn register_tablet(self: &StoreHandle, tablet: u64) -> Status;
        fn reserve_tablet_sequence(
            self: &StoreHandle, engine: &EngineHandle, tablet: u64, count: u64, timeout_us: u64,
        ) -> SequenceReservation;
        fn tablet_sequence_upper_bound(self: &StoreHandle, tablet: u64, next: &mut u64) -> Status;
        fn advance_tablet_sequence(
            self: &StoreHandle, engine: &EngineHandle, tablet: u64, next: u64, timeout_us: u64,
        ) -> Status;
        fn apply_tablet_sequence(self: &StoreHandle, payload: &[u8]) -> Status;
        fn register_pending_backfill(self: &StoreHandle, tablet: u64) -> Status;
        fn apply_backfill_record(self: &StoreHandle, payload: &[u8], commit_version: u64) -> Status;
        fn finish_backfill_commit(self: &StoreHandle, payload: &[u8], commit: &StorageCommitHandle) -> Status;
        fn finish_backfill_replay(self: &StoreHandle, payload: &[u8], recovery: &RecoveryHandle, lsn: u64) -> Status;
        fn start_backfill(
            self: &StoreHandle,
            engine: &EngineHandle,
            tablets: &[u64],
            source: BackfillSource,
            workers: usize,
            timeout_us: u64,
        ) -> Box<BackfillBuildHandle>;
        fn backfill_status(self: &BackfillBuildHandle) -> Status;
        fn contains_tablet(self: &BackfillBuildHandle, tablet: u64) -> bool;
        fn append_backfill_rows(self: &BackfillBuildHandle, tablet: u64, rows: &[Write], bytes: &[u8]) -> Status;
        fn flush_backfill_rows(self: &BackfillBuildHandle, tablet: u64) -> Status;
        fn backfill_worker_finished(self: &BackfillBuildHandle) -> Status;
        fn capture_tablet_image(
            self: &StoreHandle,
            tablet: u64,
            replay_scn: u64,
            replay_lsn: u64,
        ) -> Box<TabletImageHandle>;
        fn tablet_image_status(self: &TabletImageHandle) -> Status;
        fn export_captured_tablet_image(
            self: &TabletImageHandle,
            writer: Pin<&mut ITabletImageWriter>,
        ) -> Status;
        fn import_tablet_image(self: &StoreHandle, tablet: u64, reader: Pin<&mut ITabletImageReader>) -> Status;
        fn remove_retired_tablet(self: &StoreHandle, tablet: u64, budget: usize, done: &mut bool) -> Status;
        fn tablet_root(self: &StoreHandle, tablet: u64) -> Root;
        fn estimate_scan(
            self: &StoreHandle,
            tablet: u64,
            ranges: &[ScanBounds],
            bounds_bytes: &[u8],
            parts: usize,
            key_columns: &[u32],
        ) -> ScanEstimate;
        fn fork_tablet_commit(
            self: &StoreHandle, source: u64, target: u64, version: u64, commit: &StorageCommitHandle,
        ) -> Status;
        fn fork_tablet_replay(
            self: &StoreHandle, source: u64, target: u64, version: u64, recovery: &RecoveryHandle, lsn: u64,
        ) -> Status;
        fn start_index_verification(
            self: &StoreHandle, data: &[u64], index: &[u64], columns: &[VerificationColumn],
            defaults: &[u8], version: u64,
        ) -> Box<VerificationHandle>;
        fn advance(self: &mut VerificationHandle, budget: usize, timeout_us: u64) -> VerificationResult;
        fn insert_rows(
            self: &StoreHandle,
            engine: &EngineHandle,
            txn: &TransactionHandle,
            statement: &StatementHandle,
            target: WriteTarget,
            writes: &[Write],
            bytes: &[u8],
        ) -> InsertResult;
        fn insert_parallel_rows(
            self: &StoreHandle,
            writer: &mut WriteBranchHandle,
            target: WriteTarget,
            writes: &[Write],
            bytes: &[u8],
        ) -> InsertResult;
        fn flush_tablet(self: &StoreHandle, engine: &EngineHandle, tablet: u64, minimum: u64, timeout_us: u64) -> FlushResult;
        fn schedule_major_sum(self: &StoreHandle, tablet: u64, version: u64, column: u32, timeout_us: u64) -> Status;
        fn install_major_baseline(self: &StoreHandle, tablet: u64, version: u64) -> Status;
        fn major_sum(self: &StoreHandle, tablet: u64, version: u64, column: u32) -> MajorSumResult;
        fn resume_reclamation(self: &StoreHandle, engine: &EngineHandle, tablet: u64, timeout_us: u64) -> Status;
        fn compact_next_tablet(self: &StoreHandle, engine: &EngineHandle, budget: usize) -> Status;
        fn pin_read(self: &StoreHandle, snapshot: &SnapshotHandle, tablet: u64) -> Box<ReadHandle>;
        fn read_status(self: &ReadHandle) -> Status;
        fn count_rows(self: &ReadHandle, row_budget: usize, rows: &mut usize) -> Status;
        fn count_range_rows(
            self: &ReadHandle,
            lower_kind: BoundKind,
            lower: &[u8],
            upper_kind: BoundKind,
            upper: &[u8],
            row_budget: usize,
        ) -> RangeRowCount;
        fn get_many(self: &ReadHandle, bytes: &[u8], keys: &[ByteRange]) -> Rows;
        fn scan_page(
            self: &ReadHandle,
            lower_kind: BoundKind,
            lower: &[u8],
            upper_kind: BoundKind,
            upper: &[u8],
            reverse: bool,
            limit: usize,
            scope: ScanScope,
        ) -> Rows;
        fn open_block_sample(
            self: &ReadHandle,
            lower_kind: BoundKind,
            lower: &[u8],
            upper_kind: BoundKind,
            upper: &[u8],
            percent: f64,
            seed: u64,
            reverse: bool,
            scope: ScanScope,
        ) -> Box<BlockSampleHandle>;
        fn status(self: &BlockSampleHandle) -> Status;
        fn sample_page(self: &mut BlockSampleHandle, limit: usize) -> Rows;
    }
}

struct StoreHandle(Result<Arc<TabletStore>, Error>);
struct TabletImageHandle {
    result: Result<crate::PhysicalTablet, ffi::Status>,
    replay_scn: u64,
    replay_lsn: u64,
}
struct VerificationHandle(Result<crate::IndexVerification, ffi::Status>);
struct BackfillBuildHandle(Result<BackfillBuild, ffi::Status>);
struct ReadHandle(Result<Arc<crate::TabletRead>, ffi::Status>);
struct BlockSampleHandle(Result<crate::BlockSampleScan, ffi::Status>);

struct ImageWriter<'a>(Pin<&'a mut ffi::ITabletImageWriter>);

impl Write for ImageWriter<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.0.as_mut().write_image_bytes(bytes) {
            Ok(bytes.len())
        } else {
            Err(io::ErrorKind::BrokenPipe.into())
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct ImageReader<'a>(Pin<&'a mut ffi::ITabletImageReader>);

impl Read for ImageReader<'_> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        if bytes.is_empty() {
            return Ok(0);
        }
        let read = self.0.as_mut().read_image_bytes(bytes);
        match usize::try_from(read) {
            Ok(read) if read <= bytes.len() => Ok(read),
            _ => Err(io::ErrorKind::InvalidData.into()),
        }
    }
}

impl ffi::Status {
    fn transaction(code: transaction::BridgeCode) -> Self {
        if code == transaction::BridgeCode::Ok {
            Self::ok()
        } else {
            Self { storage: ffi::StorageCode::Transaction, transaction: code }
        }
    }

    fn ok() -> Self {
        Self {
            storage: ffi::StorageCode::Ok,
            transaction: transaction::BridgeCode::Ok,
        }
    }

    fn error(error: &Error) -> Self {
        use ffi::StorageCode as Code;
        let storage = match error {
            Error::UnregisteredTablet(_) => Code::NotRegistered,
            Error::StaleRoot => Code::StaleRoot,
            Error::CutoffPending => Code::Busy,
            Error::DeadlineExpired => Code::TimedOut,
            Error::Transfer(_) | Error::Sstable(_) | Error::Manifest(_) => Code::Io,
            Error::InvalidExport
            | Error::InvalidTablet
            | Error::Store(kv::Error::InvalidOptions) => Code::Invalid,
            Error::UnsupportedRow => Code::Unsupported,
            Error::Corrupt | Error::Store(kv::Error::Corrupt(_)) => Code::Corrupt,
            Error::Store(
                kv::Error::KeyTooLarge | kv::Error::ValueTooLarge | kv::Error::TransactionTooLarge,
            ) => Code::Limit,
            Error::Store(kv::Error::Busy) => Code::Busy,
            Error::Store(_) => Code::Io,
            Error::CommitUnknown(_) => {
                return Self::transaction(transaction::BridgeCode::CommitUnknown);
            }
            Error::Transaction(error) => {
                return Self {
                    storage: Code::Transaction,
                    transaction: error.into(),
                };
            }
        };
        Self {
            storage,
            transaction: transaction::BridgeCode::Ok,
        }
    }
}

fn transaction_status(error: transaction::Error) -> ffi::Status {
    ffi::Status::transaction((&error).into())
}

fn open_tablet_store(directory: &str) -> Box<StoreHandle> {
    let store = kv::Store::open_with_options(
        std::path::Path::new(directory),
        kv::Options::default(),
        file_io::bridge::application_durability(),
        &mut file_io::DirectorySyncSummary::default(),
    );
    Box::new(StoreHandle(store.map(TabletStore::from_store).map(Arc::new).map_err(Error::from)))
}

impl StoreHandle {
    fn estimate_scan(
        &self,
        tablet: u64,
        ranges: &[ffi::ScanBounds],
        bounds_bytes: &[u8],
        parts: usize,
        key_columns: &[u32],
    ) -> ffi::ScanEstimate {
        let mut estimate = ffi::ScanEstimate {
            status: ffi::Status::ok(), bytes: 0, split_rows: Vec::new(), row_bytes: Vec::new(),
            task_ends: Vec::new(),
        };
        let result = self.0.as_ref().map_err(ffi::Status::error).and_then(|store| {
            let plan = || {
                let decode = |kind, range: &ffi::ByteRange| {
                    let end = range.offset.checked_add(range.len).ok_or(Error::InvalidExport)?;
                    bound(kind, bounds_bytes.get(range.offset..end).ok_or(Error::InvalidExport)?)
                };
                let ranges = ranges.iter().map(|range| {
                    Ok((decode(range.lower_kind, &range.lower)?, decode(range.upper_kind, &range.upper)?))
                }).collect::<Result<Vec<_>, Error>>()?;
                let physical = store.pin(TabletId(tablet))?;
                match ranges.as_slice() {
                    &[(lower, upper)] => {
                        let (bytes, rows) = physical.estimate_scan(lower, upper, parts, key_columns)?;
                        Ok((bytes, rows, Vec::new()))
                    }
                    _ => {
                        let (bytes, ends) = physical.estimate_scan_ranges(&ranges, parts)?;
                        Ok((bytes, Vec::new(), ends))
                    }
                }
            };
            plan().map_err(|error| ffi::Status::error(&error))
        });
        match result {
            Ok((bytes, rows, ends)) => {
                estimate.bytes = bytes;
                estimate.task_ends = ends;
                for row in rows {
                    estimate.split_rows.push(ffi::ByteRange {
                        offset: estimate.row_bytes.len(),
                        len: row.len(),
                    });
                    estimate.row_bytes.extend_from_slice(&row);
                }
            }
            Err(status) => estimate.status = status,
        }
        estimate
    }
    fn reserve_tablet_sequence(
        &self, engine: &EngineHandle, tablet: u64, count: u64, timeout_us: u64,
    ) -> ffi::SequenceReservation {
        let result = (|| {
            let store = self.0.as_ref().map_err(ffi::Status::error)?;
            let engine = engine.shared_engine().map_err(transaction_status)?;
            let count = NonZeroU64::new(count).ok_or_else(|| ffi::Status::error(&Error::InvalidExport))?;
            store.reserve_sequence(engine, TabletId(tablet), count, maintenance_deadline(timeout_us)?)
                .map_err(|error| ffi::Status::error(&error))
        })();
        match result {
            Ok(range) => ffi::SequenceReservation {
                status: ffi::Status::ok(), start: range.start, end_exclusive: range.end,
            },
            Err(status) => ffi::SequenceReservation { status, start: 0, end_exclusive: 0 },
        }
    }

    fn tablet_sequence_upper_bound(&self, tablet: u64, next: &mut u64) -> ffi::Status {
        let result = self.0.as_ref().map_err(ffi::Status::error)
            .and_then(|store| store.sequence_upper_bound(TabletId(tablet)).map_err(|error| ffi::Status::error(&error)));
        result.map_or_else(|status| status, |value| {
            *next = value;
            ffi::Status::ok()
        })
    }

    fn advance_tablet_sequence(
        &self, engine: &EngineHandle, tablet: u64, next: u64, timeout_us: u64,
    ) -> ffi::Status {
        let result = (|| {
            let store = self.0.as_ref().map_err(ffi::Status::error)?;
            let engine = engine.shared_engine().map_err(transaction_status)?;
            let next = NonZeroU64::new(next).ok_or_else(|| ffi::Status::error(&Error::InvalidExport))?;
            store.advance_sequence(engine, TabletId(tablet), next, maintenance_deadline(timeout_us)?)
                .map_err(|error| ffi::Status::error(&error))
        })();
        result.map_or_else(|status| status, |_| ffi::Status::ok())
    }

    fn apply_tablet_sequence(&self, payload: &[u8]) -> ffi::Status {
        self.0.as_ref().map_err(ffi::Status::error)
            .and_then(|store| store.apply_sequence_reservation(payload).map_err(|error| ffi::Status::error(&error)))
            .map_or_else(|status| status, |_| ffi::Status::ok())
    }

    fn start_backfill(
        &self,
        engine: &EngineHandle,
        tablets: &[u64],
        source: ffi::BackfillSource,
        workers: usize,
        timeout_us: u64,
    ) -> Box<BackfillBuildHandle> {
        let result = (|| {
            let store = self.0.as_ref().map_err(ffi::Status::error)?;
            let engine = engine.shared_engine().map_err(|error| ffi::Status::error(&Error::Transaction(error)))?;
            let nonzero = |value| NonZeroU64::new(value).ok_or_else(|| ffi::Status::error(&Error::InvalidExport));
            let source = BackfillSource {
                snapshot: transaction::SnapshotId(nonzero(source.snapshot)?),
                version: nonzero(source.version)?,
                execution: nonzero(source.execution)?,
            };
            store.start_backfill(engine, tablets.iter().copied().map(TabletId),
                source, workers, maintenance_deadline(timeout_us)?)
                .map_err(|error| ffi::Status::error(&error))
        })();
        Box::new(BackfillBuildHandle(result))
    }

    fn capture_tablet_image(
        &self,
        tablet: u64,
        replay_scn: u64,
        replay_lsn: u64,
    ) -> Box<TabletImageHandle> {
        let result = self.0.as_ref().map_err(ffi::Status::error).and_then(|store| {
            store.pin(TabletId(tablet))
                .and_then(|physical| {
                    physical.validate_image(replay_scn, replay_lsn)?;
                    Ok(physical)
                })
                .map_err(|error| ffi::Status::error(&error))
        });
        Box::new(TabletImageHandle { result, replay_scn, replay_lsn })
    }

    fn import_tablet_image(
        &self,
        tablet: u64,
        reader: Pin<&mut ffi::ITabletImageReader>,
    ) -> ffi::Status {
        let result = self.0.as_ref().map_err(ffi::Status::error).and_then(|store| {
            store.read_image(TabletId(tablet), ImageReader(reader)).map_err(|error| ffi::Status::error(&error))
        });
        result.map_or_else(|status| status, |()| ffi::Status::ok())
    }

    fn open_status(&self) -> ffi::Status {
        self.0
            .as_ref()
            .map_or_else(ffi::Status::error, |_| ffi::Status::ok())
    }

    fn check_empty(&self) -> ffi::Status {
        match self.0.as_ref().map_err(ffi::Status::error).and_then(|store| {
            store.is_empty().map_err(|error| ffi::Status::error(&error))
        }) {
            Ok(true) => ffi::Status::ok(),
            Ok(false) => ffi::Status::error(&Error::StaleRoot),
            Err(status) => status,
        }
    }

    fn register_tablet(&self, tablet: u64) -> ffi::Status {
        self.0
            .as_ref()
            .map_err(ffi::Status::error)
            .and_then(|store| {
                store
                    .register(TabletId(tablet))
                    .map_err(|error| ffi::Status::error(&error))
            })
            .err()
            .unwrap_or_else(ffi::Status::ok)
    }

    fn register_pending_backfill(&self, tablet: u64) -> ffi::Status {
        let result = self.0.as_ref().map_err(ffi::Status::error).and_then(|store| {
            store.register_pending_backfill(TabletId(tablet)).map_err(|error| ffi::Status::error(&error))
        });
        result.err().unwrap_or_else(ffi::Status::ok)
    }

    fn apply_backfill_record(&self, payload: &[u8], commit_version: u64) -> ffi::Status {
        match self.0.as_ref() {
            Ok(store) => match store.apply_backfill_record(payload, commit_version) {
                Ok(()) => ffi::Status::ok(),
                Err(error) => ffi::Status::error(&error),
            },
            Err(error) => ffi::Status::error(error),
        }
    }

    fn finish_backfill_commit(
        &self, payload: &[u8], handle: &transaction::StorageCommitHandle,
    ) -> ffi::Status {
        let result = (|| {
            let store = self.0.as_ref().map_err(ffi::Status::error)?;
            let commit = handle.effect_commit().map_err(|error| ffi::Status::error(&Error::Transaction(error)))?;
            store.apply_backfill_finish(payload, commit.version(), commit.lsn(), |tablet, lower, through| {
                commit.stream_source_rows(tablet, lower, through)
            }).map_err(|error| ffi::Status::error(&error))
        })();
        result.err().unwrap_or_else(ffi::Status::ok)
    }

    fn finish_backfill_replay(
        &self, payload: &[u8], handle: &transaction::RecoveryHandle, lsn: u64,
    ) -> ffi::Status {
        let result = (|| {
            let store = self.0.as_ref().map_err(ffi::Status::error)?;
            let (recovery, effect) = handle.effect_replay(lsn)
                .map_err(|error| ffi::Status::error(&Error::Transaction(error)))?;
            store.apply_backfill_finish(payload, effect.version, lsn, |tablet, lower, through| {
                recovery.stream_effect_source_rows(lsn, tablet, lower, through)
            }).map_err(|error| ffi::Status::error(&error))
        })();
        result.err().unwrap_or_else(ffi::Status::ok)
    }

    fn tablet_root(&self, tablet: u64) -> ffi::Root {
        let result = self
            .0
            .as_ref()
            .map_err(ffi::Status::error)
            .and_then(|store| {
                store
                    .pin(TabletId(tablet))
                    .map(|pin| pin.restore_point())
                    .map_err(|error| ffi::Status::error(&error))
            });
        ffi::Root::from_result(result)
    }

    fn remove_retired_tablet(&self, tablet: u64, budget: usize, done: &mut bool) -> ffi::Status {
        let result = (|| {
            let store = self.0.as_ref().map_err(ffi::Status::error)?;
            let budget = std::num::NonZeroUsize::new(budget)
                .ok_or_else(|| ffi::Status::error(&Error::InvalidTablet))?;
            *done = store.remove_retired_tablet(TabletId(tablet), budget)
                .map_err(|error| ffi::Status::error(&error))?;
            Ok(())
        })();
        result.map_or_else(|status| status, |_| ffi::Status::ok())
    }

    fn insert_rows(
        &self,
        engine: &EngineHandle,
        txn: &TransactionHandle,
        statement: &StatementHandle,
        target: transaction::BridgeWriteTarget,
        writes: &[transaction::BridgeWrite],
        bytes: &[u8],
    ) -> ffi::InsertResult {
        let result = (|| {
            let engine = engine.native().map_err(transaction_status)?;
            let txn = txn.native().map_err(transaction_status)?;
            let statement = statement.native().map_err(transaction_status)?;
            let snapshot = engine.statement_snapshot(statement).map_err(transaction_status)?;
            self.insert_rows_at(&snapshot, target, writes, bytes, |target, rows, base| {
                engine.insert_statement_batch(txn, statement, target, rows, base)
            })
        })();
        result.into()
    }

    fn insert_parallel_rows(
        &self,
        writer: &mut WriteBranchHandle,
        target: transaction::BridgeWriteTarget,
        writes: &[transaction::BridgeWrite],
        bytes: &[u8],
    ) -> ffi::InsertResult {
        writer.statement_snapshot().map_err(transaction_status).and_then(|snapshot| {
            self.insert_rows_at(&snapshot, target, writes, bytes, |target, rows, base| {
                writer.insert_batch(target, rows, base)
            })
        }).into()
    }

    fn insert_rows_at(
        &self,
        snapshot: &transaction::Snapshot,
        target: transaction::BridgeWriteTarget,
        writes: &[transaction::BridgeWrite],
        bytes: &[u8],
        insert: impl FnMut(transaction::WriteTarget, &[transaction::Mutation<'_>], transaction::InsertBase<'_>)
            -> transaction::Result<()>,
    ) -> Result<transaction::BridgeInsertResult, ffi::Status> {
        let store = self.0.as_ref().map_err(ffi::Status::error)?;
        let target = transaction::WriteTarget::from(target);
        let mutations = transaction::decode_insert_writes(writes, bytes).map_err(transaction_status)?;
        store.with_insert_base(snapshot, target.tablet, &mutations, |base| {
            transaction::insert_decoded_batches(target, &mutations, base, insert)
        }).map_err(|error| ffi::Status::error(&error))
    }

    fn fork_tablet_commit(
        &self, source: u64, target: u64, version: u64, commit: &transaction::StorageCommitHandle,
    ) -> ffi::Status {
        let result = (|| {
            let store = self.0.as_ref().map_err(ffi::Status::error)?;
            let commit = commit.effect_commit().map_err(transaction_status)?;
            let snapshot = commit.source_snapshot(version).map_err(transaction_status)?;
            store.fork_tablet(TabletId(source), TabletId(target), &snapshot, commit.lsn())
                .map_err(|error| ffi::Status::error(&error))
        })();
        result.err().unwrap_or_else(ffi::Status::ok)
    }

    fn fork_tablet_replay(
        &self, source: u64, target: u64, version: u64, recovery: &transaction::RecoveryHandle, lsn: u64,
    ) -> ffi::Status {
        let result = (|| {
            let store = self.0.as_ref().map_err(ffi::Status::error)?;
            let (recovery, _) = recovery.effect_replay(lsn).map_err(transaction_status)?;
            let snapshot = recovery.effect_source_snapshot(lsn, version).map_err(transaction_status)?;
            store.fork_tablet(TabletId(source), TabletId(target), &snapshot, lsn)
                .map_err(|error| ffi::Status::error(&error))
        })();
        result.err().unwrap_or_else(ffi::Status::ok)
    }

    fn start_index_verification(
        &self, data: &[u64], index: &[u64], columns: &[ffi::VerificationColumn],
        defaults: &[u8], version: u64,
    ) -> Box<VerificationHandle> {
        let result = (|| {
            let store = self.0.as_ref().map_err(ffi::Status::error)?;
            let data: Vec<_> = data.iter().copied().map(TabletId).collect();
            let index: Vec<_> = index.iter().copied().map(TabletId).collect();
            let columns = columns.iter().map(|column| {
                let bytes = if column.default_is_null {
                    None
                } else {
                    let range = &column.default_bytes;
                    range.offset.checked_add(range.len)
                        .and_then(|end| defaults.get(range.offset..end))
                        .map(Some).ok_or_else(|| ffi::Status::error(&Error::InvalidExport))?
                };
                Ok(crate::IndexColumn { id: column.id, default: bytes.map(<[u8]>::to_vec) })
            }).collect::<Result<Vec<_>, ffi::Status>>()?;
            store.start_index_verification(data, index, columns, version)
                .map_err(|error| ffi::Status::error(&error))
        })();
        Box::new(VerificationHandle(result))
    }

    fn flush_tablet(&self, engine: &EngineHandle, tablet: u64, minimum: u64, timeout_us: u64) -> ffi::FlushResult {
        let result = (|| {
            let store = self.0.as_ref().map_err(ffi::Status::error)?;
            let engine = engine.native().map_err(transaction_status)?;
            let deadline = maintenance_deadline(timeout_us)?;
            Ok(store.flush_and_reclaim(engine, TabletId(tablet), minimum, deadline))
        })();
        match result {
            Ok(outcome) => {
                let (status, through) = match outcome.result {
                    Ok(through) => (ffi::Status::ok(), through),
                    Err(error) => (ffi::Status::error(&error), 0),
                };
                ffi::FlushResult { status, through, published_through: outcome.published_through }
            }
            Err(status) => ffi::FlushResult { status, through: 0, published_through: 0 },
        }
    }

    fn schedule_major_sum(&self, tablet: u64, version: u64, column: u32, timeout_us: u64) -> ffi::Status {
        let result = (|| {
            let store = self.0.as_ref().map_err(ffi::Status::error)?;
            let deadline = maintenance_deadline(timeout_us)?;
            let budget = std::num::NonZeroUsize::new(65_536).unwrap();
            match store.schedule_major_sum(TabletId(tablet), version, column, budget, deadline) {
                Ok(true) => Ok(()),
                Ok(false) => Err(ffi::Status::error(&Error::CutoffPending)),
                Err(error) => Err(ffi::Status::error(&error)),
            }
        })();
        result.map_or_else(|status| status, |()| ffi::Status::ok())
    }

    fn install_major_baseline(&self, tablet: u64, version: u64) -> ffi::Status {
        let result = self.0.as_ref().map_err(ffi::Status::error).and_then(|store| {
            store.install_major_baseline(TabletId(tablet), version).map_err(|error| ffi::Status::error(&error))
        });
        result.map_or_else(|status| status, |()| ffi::Status::ok())
    }

    fn major_sum(&self, tablet: u64, version: u64, column: u32) -> ffi::MajorSumResult {
        let result = (|| {
            let store = self.0.as_ref().map_err(ffi::Status::error)?;
            let physical = store.pin(TabletId(tablet)).map_err(|error| ffi::Status::error(&error))?;
            match physical.major_sum(version).map_err(|error| ffi::Status::error(&error))? {
                Some(stat) if column == 0 || stat.column == column => Ok((stat.version, stat.sum as f64)),
                None => Ok((0, 0.0)),
                _ => Err(ffi::Status::error(&Error::Corrupt)),
            }
        })();
        match result {
            Ok((version, sum)) => ffi::MajorSumResult { status: ffi::Status::ok(), version, sum },
            Err(status) => ffi::MajorSumResult { status, version: 0, sum: 0.0 },
        }
    }

    fn pin_read(&self, snapshot: &SnapshotHandle, tablet: u64) -> Box<ReadHandle> {
        let read = self
            .0
            .as_ref()
            .map_err(ffi::Status::error)
            .and_then(|store| {
                snapshot
                    .native()
                    .map_err(Error::Transaction)
                    .and_then(|snapshot| store.pin_read(TabletId(tablet), snapshot))
                    .map_err(|error| ffi::Status::error(&error))
            });
        Box::new(ReadHandle(read.map(Arc::new)))
    }

    fn resume_reclamation(&self, engine: &EngineHandle, tablet: u64, timeout_us: u64) -> ffi::Status {
        let result = (|| {
            let store = self.0.as_ref().map_err(ffi::Status::error)?;
            let engine = engine.native().map_err(transaction_status)?;
            let deadline = maintenance_deadline(timeout_us)?;
            store.resume_resident_eviction(engine, TabletId(tablet), deadline)
                .map_err(|error| ffi::Status::error(&error))
        })();
        result.map_or_else(|status| status, |_| ffi::Status::ok())
    }

    fn compact_next_tablet(&self, engine: &EngineHandle, budget: usize) -> ffi::Status {
        let result = (|| {
            let store = self.0.as_ref().map_err(ffi::Status::error)?;
            let engine = engine.native().map_err(transaction_status)?;
            // Preserve the legacy argument check. One call attempts one whole tablet.
            if budget == 0 {
                return Err(ffi::Status::error(&Error::InvalidExport));
            }
            store.compact_next_tablet_history(engine.reader())
                .map_err(|error| ffi::Status::error(&error))
        })();
        result.map_or_else(|status| status, |_| ffi::Status::ok())
    }
}

impl TabletImageHandle {
    fn tablet_image_status(&self) -> ffi::Status {
        self.result.as_ref().map_or_else(|status| *status, |_| ffi::Status::ok())
    }

    fn export_captured_tablet_image(&self, writer: Pin<&mut ffi::ITabletImageWriter>) -> ffi::Status {
        let result = self.result.as_ref().map_err(|status| *status).and_then(|physical| {
            let writer = BufWriter::with_capacity(1024 * 1024, ImageWriter(writer));
            physical.write_image(writer, self.replay_scn, self.replay_lsn)
                .map_err(|error| ffi::Status::error(&error))
        });
        result.map_or_else(|status| status, |()| ffi::Status::ok())
    }
}

impl VerificationHandle {
    fn advance(&mut self, budget: usize, timeout_us: u64) -> ffi::VerificationResult {
        let result = (|| {
            let verification = self.0.as_mut().map_err(|status| *status)?;
            let budget = NonZeroUsize::new(budget).ok_or_else(|| ffi::Status::error(&Error::InvalidExport))?;
            let deadline = maintenance_deadline(timeout_us)?;
            verification.advance(budget, deadline).map_err(|error| ffi::Status::error(&error))
        })();
        let complete = matches!(result, Ok(Some(_)));
        let (status, check) = match result {
            Ok(check) => (ffi::Status::ok(), check),
            Err(status) => (status, None),
        };
        ffi::VerificationResult {
            status,
            complete,
            data_rows: check.map_or(0, |check| check.data.rows),
            index_rows: check.map_or(0, |check| check.index.rows),
            data_hash: check.map_or(0, |check| check.data.hash),
            index_hash: check.map_or(0, |check| check.index.hash),
        }
    }
}

impl BackfillBuildHandle {
    fn backfill_status(&self) -> ffi::Status {
        self.0.as_ref().map_or_else(|status| *status, |_| ffi::Status::ok())
    }

    fn contains_tablet(&self, tablet: u64) -> bool {
        self.0.as_ref().is_ok_and(|build| build.contains(TabletId(tablet)))
    }

    fn append_backfill_rows(&self, tablet: u64, rows: &[ffi::Write], bytes: &[u8]) -> ffi::Status {
        self.with_build(|build| {
            let rows = transaction::decode_insert_writes(rows, bytes).map_err(Error::Transaction)?;
            build.append(TabletId(tablet), rows.iter().map(|row| (row.key(), row.full_value().unwrap())))
        })
    }

    fn flush_backfill_rows(&self, tablet: u64) -> ffi::Status {
        self.with_build(|build| build.flush(TabletId(tablet)))
    }

    fn backfill_worker_finished(&self) -> ffi::Status {
        self.with_build(BackfillBuild::worker_finished)
    }

    fn with_build(&self, apply: impl FnOnce(&BackfillBuild) -> Result<(), Error>) -> ffi::Status {
        match &self.0 {
            Ok(build) => apply(build).map_or_else(|error| ffi::Status::error(&error), |_| ffi::Status::ok()),
            Err(status) => *status,
        }
    }
}

impl From<Result<transaction::BridgeInsertResult, ffi::Status>> for ffi::InsertResult {
    fn from(result: Result<transaction::BridgeInsertResult, ffi::Status>) -> Self {
        match result {
            Ok(result) => Self {
                status: ffi::Status::transaction(result.code),
                duplicate_row: result.duplicate_row,
                applied_rows: result.applied_rows,
            },
            Err(status) => Self { status, duplicate_row: 0, applied_rows: 0 },
        }
    }
}

impl ReadHandle {
    #[allow(clippy::too_many_arguments)]
    fn open_block_sample(
        &self,
        lower_kind: ffi::BoundKind,
        lower: &[u8],
        upper_kind: ffi::BoundKind,
        upper: &[u8],
        percent: f64,
        seed: u64,
        reverse: bool,
        scope: ffi::ScanScope,
    ) -> Box<BlockSampleHandle> {
        let sample = self.0.as_ref().map_err(|status| *status).and_then(|read| {
            (|| {
                crate::BlockSampleScan::new(
                    Arc::clone(read), bound(lower_kind, lower)?, bound(upper_kind, upper)?,
                    percent, seed, reverse, scan_scope(scope)?,
                )
            })().map_err(|error| ffi::Status::error(&error))
        });
        Box::new(BlockSampleHandle(sample))
    }

    fn read_status(&self) -> ffi::Status {
        self.0
            .as_ref()
            .map_or_else(|status| *status, |_| ffi::Status::ok())
    }

    fn count_rows(&self, row_budget: usize, rows: &mut usize) -> ffi::Status {
        let read = match &self.0 {
            Ok(read) => read,
            Err(status) => return *status,
        };
        match read.count_rows(row_budget) {
            Ok(Some(count)) => {
                *rows = count;
                ffi::Status::ok()
            }
            Ok(None) => ffi::Status {
                storage: ffi::StorageCode::Unsupported,
                ..ffi::Status::ok()
            },
            Err(error) => ffi::Status::error(&error),
        }
    }

    fn get_many(&self, bytes: &[u8], keys: &[ffi::ByteRange]) -> ffi::Rows {
        self.with_read(|read, rows| {
            let keys = keys
                .iter()
                .map(|key| {
                    key.offset
                        .checked_add(key.len)
                        .and_then(|end| bytes.get(key.offset..end))
                        .ok_or(Error::InvalidExport)
                })
                .collect::<Result<Vec<_>, _>>()?;
            for row in read.get_many(&keys)? {
                rows.push(&[], row);
            }
            Ok(())
        })
    }

    fn count_range_rows(
        &self,
        lower_kind: ffi::BoundKind,
        lower: &[u8],
        upper_kind: ffi::BoundKind,
        upper: &[u8],
        row_budget: usize,
    ) -> ffi::RangeRowCount {
        let result = self.0.as_ref().map_err(|status| *status).and_then(|read| {
            (|| read.count_range_rows(bound(lower_kind, lower)?, bound(upper_kind, upper)?, row_budget))()
                .map_err(|error| ffi::Status::error(&error))
        });
        match result {
            Ok((rows, complete)) => ffi::RangeRowCount { status: ffi::Status::ok(), rows, complete },
            Err(status) => ffi::RangeRowCount { status, rows: 0, complete: false },
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn scan_page(
        &self,
        lower_kind: ffi::BoundKind,
        lower: &[u8],
        upper_kind: ffi::BoundKind,
        upper: &[u8],
        reverse: bool,
        limit: usize,
        scope: ffi::ScanScope,
    ) -> ffi::Rows {
        self.with_read(|read, rows| {
            let range = ScanRange {
                lower: bound(lower_kind, lower)?,
                upper: bound(upper_kind, upper)?,
                reverse,
                limit,
            };
            for entry in read.scan_in_scope(range, scan_scope(scope)?)? {
                let (key, row) = entry?;
                rows.push(&key, Some(row));
            }
            Ok(())
        })
    }

    fn with_read(
        &self,
        read: impl FnOnce(&crate::TabletRead, &mut ffi::Rows) -> Result<(), Error>,
    ) -> ffi::Rows {
        let mut rows = ffi::Rows {
            status: ffi::Status::ok(),
            rows: Vec::new(),
            bytes: Vec::new(),
        };
        let result = self
            .0
            .as_ref()
            .map_err(|status| *status)
            .and_then(|pin| read(pin, &mut rows).map_err(|error| ffi::Status::error(&error)));
        if let Err(status) = result {
            return ffi::Rows {
                status,
                rows: Vec::new(),
                bytes: Vec::new(),
            };
        }
        rows
    }
}

impl BlockSampleHandle {
    fn status(&self) -> ffi::Status {
        self.0.as_ref().map_or_else(|status| *status, |_| ffi::Status::ok())
    }

    fn sample_page(&mut self, limit: usize) -> ffi::Rows {
        let mut rows = ffi::Rows { status: ffi::Status::ok(), rows: Vec::new(), bytes: Vec::new() };
        let result = self.0.as_mut().map_err(|status| *status).and_then(|sample| {
            sample.read_page(limit, |key, row| rows.push(key, Some(row)))
                .map_err(|error| ffi::Status::error(&error))
        });
        match result {
            Ok(()) => rows,
            Err(status) => ffi::Rows { status, rows: Vec::new(), bytes: Vec::new() },
        }
    }
}

impl ffi::Root {
    fn from_result(result: Result<crate::TabletRestorePoint, ffi::Status>) -> Self {
        match result {
            Ok(point) => Self {
                status: ffi::Status::ok(),
                through: point.coverage.map_or(0, |root| root.through),
                replay_lsn: point.coverage.map_or(0, |root| root.replay_lsn),
                backfill: point.backfill.is_some(),
            },
            Err(status) => Self {
                status,
                through: 0,
                replay_lsn: 0,
                backfill: false,
            },
        }
    }
}

fn maintenance_deadline(timeout_us: u64) -> Result<Instant, ffi::Status> {
    Instant::now()
        .checked_add(Duration::from_micros(timeout_us))
        .ok_or_else(|| ffi::Status::error(&Error::InvalidExport))
}

impl ffi::Rows {
    fn push(&mut self, key: &[u8], row: Option<VisibleRow>) {
        let key = self.append(key);
        let (found, own_write, version, value) = match row {
            Some(row) => {
                let (own, version) = match row.version {
                    VisibleVersion::OwnWrite => (true, 0),
                    VisibleVersion::Committed { version } => (false, version),
                };
                (true, own, version, self.append(&row.value))
            }
            None => (false, false, 0, self.append(&[])),
        };
        self.rows.push(ffi::Row {
            found,
            own_write,
            version,
            key,
            value,
        });
    }

    fn append(&mut self, bytes: &[u8]) -> ffi::ByteRange {
        let range = ffi::ByteRange {
            offset: self.bytes.len(),
            len: bytes.len(),
        };
        self.bytes.extend(bytes);
        range
    }
}

fn scan_scope(scope: ffi::ScanScope) -> Result<crate::ScanScope, Error> {
    match scope {
        ffi::ScanScope::All => Ok(crate::ScanScope::All),
        ffi::ScanScope::Base => Ok(crate::ScanScope::Base),
        ffi::ScanScope::Incremental => Ok(crate::ScanScope::Incremental),
        _ => Err(Error::InvalidExport),
    }
}

fn bound(kind: ffi::BoundKind, key: &[u8]) -> Result<Bound<&[u8]>, Error> {
    match kind {
        ffi::BoundKind::Unbounded => Ok(Bound::Unbounded),
        ffi::BoundKind::Included => Ok(Bound::Included(key)),
        ffi::BoundKind::Excluded => Ok(Bound::Excluded(key)),
        _ => Err(Error::InvalidExport),
    }
}

impl From<ffi::PublicationCoverage> for transaction::TabletPublication {
    fn from(coverage: ffi::PublicationCoverage) -> Self {
        Self {
            tablet: transaction::TabletId(coverage.tablet),
            from_exclusive: coverage.from_exclusive,
            through: coverage.through,
            replay_lsn: coverage.replay_lsn,
        }
    }
}

fn certify_tablet_read(coverage: ffi::PublicationCoverage, tables: &[ffi::CoverageTable]) -> bool {
    use crate::table_set::{ReadTable, TableVersion};
    crate::table_set::certifies_publication(
        coverage.into(),
        tables.iter().map(|entry| {
            let table = TableVersion {
                tablet: transaction::TabletId(entry.tablet),
                committed_upper: entry.committed_upper,
                certified_through: entry.certified_through,
            };
            if entry.major {
                ReadTable::Major(table)
            } else {
                ReadTable::Minor {
                    table,
                    start: entry.start,
                    end: entry.end,
                }
            }
        }),
    )
}

fn extends_tablet_publication(
    previous: ffi::PublicationCoverage,
    next: ffi::PublicationCoverage,
    physical_start: u64,
    physical_end: u64,
) -> bool {
    let has_previous =
        previous.from_exclusive != 0 || previous.through != 0 || previous.replay_lsn != 0;
    crate::table_set::extends_publication(
        has_previous.then(|| previous.into()),
        next.into(),
        physical_start,
        physical_end,
    )
}

fn first_read_minor(base: ffi::MinorReadBase, minors: &[ffi::MinorTable]) -> usize {
    use crate::table_set::{MajorCoverage, MinorTable, ReadBase};
    crate::table_set::first_read_minor(
        ReadBase {
            tablet: transaction::TabletId(base.tablet),
            data_version: base.data_version,
            last_scn: base.last_scn_valid.then_some(base.last_scn),
            compare_commit_version: base.compare_commit_version,
            major: base.is_major.then_some(MajorCoverage {
                tablet: transaction::TabletId(base.base_tablet),
                through: base.base_coverage,
            }),
            published_through: (base.published_through != 0).then_some(base.published_through),
        },
        minors.iter().map(|minor| MinorTable {
            tablet: transaction::TabletId(minor.tablet),
            committed_upper: minor.committed_upper,
            certified_through: minor.certified_through,
            end_scn: minor.end_valid.then_some(minor.end_scn),
            has_pending: minor.has_pending,
        }),
    )
    .unwrap_or(minors.len())
}

fn minor_extends_major(
    minor_tablet: u64,
    minor_through: u64,
    is_major: bool,
    base_tablet: u64,
    base_through: u64,
) -> bool {
    crate::table_set::minor_extends_major(
        transaction::TabletId(minor_tablet),
        minor_through,
        is_major.then_some(crate::table_set::MajorCoverage {
            tablet: transaction::TabletId(base_tablet),
            through: base_through,
        }),
    )
}

impl From<&ffi::OverlayVersion> for crate::row_merge::Overlay {
    fn from(change: &ffi::OverlayVersion) -> Self {
        Self {
            version: if change.own_write {
                transaction::VisibleVersion::OwnWrite
            } else {
                transaction::VisibleVersion::Committed {
                    version: change.version,
                }
            },
            delta: change.is_delta.then_some(crate::row_merge::DeltaBase {
                version: change.base_version,
                sequence: change.base_sequence,
            }),
        }
    }
}

impl From<crate::row_merge::MergeChoice> for ffi::MergeChoice {
    fn from(choice: crate::row_merge::MergeChoice) -> Self {
        use crate::row_merge::MergeChoice;
        match choice {
            MergeChoice::Physical => Self::Physical,
            MergeChoice::Overlay => Self::Overlay,
            MergeChoice::ProbeMinor => Self::ProbeMinor,
            MergeChoice::Invalid => Self::Invalid,
            MergeChoice::Unsupported => Self::Unsupported,
        }
    }
}

fn plan_tablet_row_merge(
    change: &ffi::OverlayVersion,
    read: ffi::PinnedMergeRead,
    tables: &[ffi::MergeTable],
    has_physical_key: bool,
) -> ffi::MergePlan {
    use crate::row_merge::{Overlay, PinnedRead, Probe, RowTable, TableKind};
    let change = Overlay::from(change);
    if !change.valid() {
        return ffi::MergePlan {
            choice: ffi::MergeChoice::Invalid,
            history: ffi::MergeHistory::default(),
        };
    }
    let read = PinnedRead {
        major_snapshot: read.major_snapshot,
        major_physical_upper: read.major_physical_upper,
        publication: (read.publication_through != 0)
            .then_some((read.publication_from, read.publication_through)),
        coverage_eligible: read.coverage_eligible,
        filters_truncated_rows: read.filters_truncated_rows,
        has_pending: read.has_pending,
    };
    let history = read.history(tables.iter().map(|table| RowTable {
        kind: match table.kind {
            ffi::MergeTableKind::Major => TableKind::Major {
                snapshot: table.snapshot,
                physical_upper: table.physical_upper,
            },
            ffi::MergeTableKind::Minor => TableKind::Minor,
            _ => TableKind::Other,
        },
        committed_upper: table.committed_upper,
        transaction_upper: table.transaction_upper,
        has_pending: table.has_pending,
    }));
    let Some(history) = history else {
        return ffi::MergePlan {
            choice: ffi::MergeChoice::Unsupported,
            history: ffi::MergeHistory::default(),
        };
    };
    let (certified_from, certified_through) = history.certified.unwrap_or_default();
    let probe = if has_physical_key {
        Probe::Unread
    } else {
        Probe::NoPhysicalKey
    };
    ffi::MergePlan {
        choice: history.resolve(change, probe).into(),
        history: ffi::MergeHistory {
            major_snapshot: history.major_snapshot,
            major_upper: history.major_upper,
            physical_upper: history.physical_upper,
            certified_from,
            certified_through,
            probe_eligible: history.probe_eligible,
            simple_base: history.simple_base,
            filters_truncated_rows: history.filters_truncated_rows,
        },
    }
}

fn finish_tablet_row_merge(
    change: &ffi::OverlayVersion,
    history: &ffi::MergeHistory,
    minor: ffi::ProbedMinorRow,
) -> ffi::MergeChoice {
    use crate::row_merge::{MinorRow, Probe, ReadHistory};
    ReadHistory {
        major_snapshot: history.major_snapshot,
        major_upper: history.major_upper,
        physical_upper: history.physical_upper,
        certified: (history.certified_through != 0)
            .then_some((history.certified_from, history.certified_through)),
        probe_eligible: history.probe_eligible,
        simple_base: history.simple_base,
        filters_truncated_rows: history.filters_truncated_rows,
    }
    .resolve(
        change.into(),
        Probe::Observed(MinorRow {
            version: minor.version,
            sequence: minor.sequence,
            deleted: minor.deleted,
            resolved_pending: minor.resolved_pending,
        }),
    )
    .into()
}

fn next_frozen_sstable_page(
    frozen: &mut transaction::FrozenTabletHandle,
    max_rows: usize,
    target_bytes: usize,
) -> ffi::FrozenSstablePage {
    use crate::frozen_sstable::{PagePlan, RowAction};
    let result = frozen.visit_page(max_rows, target_bytes, |page| {
        PagePlan::prepare(
            page.rows,
            page.previous_key,
            page.next_key,
            page.lower_exclusive,
            page.through,
        )
        .map(|plan| {
            let mut output = ffi::FrozenSstablePage {
                code: transaction::BridgeCode::Ok,
                rows: Vec::with_capacity(plan.rows.len()),
                bytes: Vec::new(),
                predecessors: Vec::with_capacity(plan.predecessors.len()),
                indices: Vec::new(),
            };
            let mut pack = |bytes: &[u8]| {
                let offset = output.bytes.len();
                output.bytes.extend_from_slice(bytes);
                ffi::ByteRange {
                    offset,
                    len: bytes.len(),
                }
            };
            for row in plan.rows {
                output.rows.push(ffi::FrozenSstableRow {
                    key: pack(row.key),
                    payload: pack(row.payload),
                    shadow: pack(row.shadow),
                    physical_version: row.physical_version,
                    physical_sequence: row.physical_sequence,
                    transaction: row.transaction,
                    action: match row.action {
                        RowAction::Insert => ffi::FrozenRowAction::Insert,
                        RowAction::Update => ffi::FrozenRowAction::Update,
                        RowAction::Delete => ffi::FrozenRowAction::Delete,
                        RowAction::DeleteWithoutCount => ffi::FrozenRowAction::DeleteWithoutCount,
                    },
                    first: row.first,
                    last: row.last,
                    sparse: row.sparse,
                    emit_shadow: row.emit_shadow,
                    needs_predecessor: row.needs_predecessor,
                    shadow_needs_predecessor: row.shadow_needs_predecessor,
                });
            }
            for (version, indices) in plan.predecessors {
                let offset = output.indices.len();
                output.indices.extend_from_slice(&indices);
                output.predecessors.push(ffi::FrozenPredecessorRead {
                    version,
                    indices: ffi::ByteRange {
                        offset,
                        len: indices.len(),
                    },
                });
            }
            output
        })
    });
    result.unwrap_or_else(|error| ffi::FrozenSstablePage {
        code: transaction::BridgeCode::from(&error),
        rows: Vec::new(),
        bytes: Vec::new(),
        predecessors: Vec::new(),
        indices: Vec::new(),
    })
}

fn index_callback_result(code: i32) -> Result<(), i32> {
    if code == 0 { Ok(()) } else { Err(code) }
}

struct PhysicalRangeProbe<'a> {
    reader: Pin<&'a mut ffi::IIndexRangeReader>,
    rows: i64,
}

impl crate::index_read::RangeProbe for PhysicalRangeProbe<'_> {
    type Error = i32;

    fn start(&mut self) -> Result<crate::index_read::Start, i32> {
        let mut found = ffi::IndexStartProbe {
            index: -1,
            equal: false,
            right_floor: 0,
            right_ceiling: self.rows,
        };
        index_callback_result(self.reader.as_mut().seek_start(&mut found))?;
        Ok(crate::index_read::Start {
            index: found.index,
            equal: found.equal,
            right_floor: found.right_floor,
            right_ceiling: found.right_ceiling,
        })
    }

    fn end(&mut self, begin: i64, lower_bound: bool) -> Result<crate::index_read::End, i32> {
        let mut found = ffi::IndexEndProbe {
            index: -1,
            equal: false,
        };
        index_callback_result(
            self.reader
                .as_mut()
                .seek_end(begin, lower_bound, &mut found),
        )?;
        Ok(crate::index_read::End {
            index: found.index,
            equal: found.equal,
        })
    }
}

fn locate_index_range(
    input: ffi::IndexRangeInput,
    reader: Pin<&mut ffi::IIndexRangeReader>,
) -> ffi::IndexRangeResult {
    use crate::index_read::{EndRule, LocateError, Range};
    use ffi::{IndexRangeCode, IndexRangeEnd};
    let mut result = ffi::IndexRangeResult {
        code: IndexRangeCode::Invalid,
        probe_error: 0,
        begin: -1,
        end: -1,
    };
    let end_rule = match input.end_rule {
        IndexRangeEnd::Data => EndRule::DataRows,
        IndexRangeEnd::RawIndex => EndRule::RawIndex {
            precise_key: input.precise_end,
        },
        IndexRangeEnd::CachedIndex => EndRule::CachedIndex,
        _ => return result,
    };
    let range = Range {
        rows: input.rows,
        left: input.left_bounded.then_some(input.left_inclusive),
        right: input.right_bounded.then_some(input.right_inclusive),
        end_rule,
    };
    let mut reader = PhysicalRangeProbe {
        reader,
        rows: input.rows,
    };
    result.code = match crate::index_read::locate(range, &mut reader) {
        Ok((begin, end)) => {
            result.begin = begin;
            result.end = end;
            IndexRangeCode::Ok
        }
        Err(LocateError::Beyond) => IndexRangeCode::Beyond,
        Err(LocateError::Invalid) => IndexRangeCode::Invalid,
        Err(LocateError::Lookup(error)) => {
            result.probe_error = error;
            IndexRangeCode::ProbeFailed
        }
    };
    result
}
