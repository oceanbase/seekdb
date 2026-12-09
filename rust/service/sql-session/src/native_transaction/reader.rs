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

use super::{
    check_code, signed_value_fits, ExecutionError, IndexStorage, ReadCursor, ReadStatement,
    ScanBounds, Statement, StorageTable, INVALID_PHYSICAL_ROW,
};
use crate::native_bridge::ffi::{capture_scan_snapshot, NativeColumnType, NativeRowLayout, ScanSnapshot};
use super::storage::{self, RowRef};
use table_scan::{IndexKey, IndexRange, Scan, ScanRequest};
use crate::native_catalog::{Access, Table};
use cxx::UniquePtr;
use row_data::{Row, RowLayout, Value, ValueRef};
use executor::{
    AnnReader, CandidateLookup, Cursor, FulltextReader, FulltextSource, IndexReader,
    PartitionReader, PartitionedReader, ReadControl, ReadInterruption, ReadTypes, ScanReader,
};
use std::ops::RangeInclusive;
use std::sync::atomic::AtomicBool;
use table_access::point_adapter;

// The C++ object owns an immutable copy of the statement snapshot, sequence and deadline.
// Each worker opens and drops its own cursor before the borrowed statement can end.
unsafe impl Sync for ScanSnapshot {}

struct PartitionSnapshot<'a> {
    owner: UniquePtr<ScanSnapshot>,
    table: &'a StorageTable,
}

impl PartitionReader for PartitionSnapshot<'_> {
    type Error = ExecutionError;

    fn open(
        &self,
        keys: RangeInclusive<i64>,
    ) -> Result<impl Cursor<Error = ExecutionError> + '_, ExecutionError> {
        let mut code = 0;
        let raw = self.owner.open_partition(
            self.table.id,
            self.table.tablet_id,
            self.table.catalog_version,
            self.table.table_version,
            &self.table.layout,
            *keys.start(),
            *keys.end(),
            &mut code,
        );
        check_code(code)?;
        if raw.is_null() {
            return Err(ExecutionError::InvalidHandle);
        }
        Ok(ReadCursor {
            raw,
            layout: &self.table.layout,
            row_layout: &self.table.row_layout,
            point: None,
            done: false,
        })
    }
}

impl Cursor for ReadCursor<'_> {
    type Error = ExecutionError;
    fn advance(&mut self) -> Result<Option<impl Row + '_>, ExecutionError> {
        ReadCursor::advance(self)
    }
}

impl From<ReadInterruption> for ExecutionError {
    fn from(interruption: ReadInterruption) -> Self {
        match interruption {
            ReadInterruption::Cancelled | ReadInterruption::Disconnected => Self::Engine(crate::native_connection::QUERY_INTERRUPTED),
            ReadInterruption::TimedOut => Self::Engine(-4012),
            ReadInterruption::TransactionTimedOut => Self::Engine(-6210),
        }
    }
}

impl ReadTypes for ReadStatement<'_, '_, '_> {
    type Table = Table;
    type Error = ExecutionError;
}

impl ScanReader for ReadStatement<'_, '_, '_> {
    type Storage = StorageTable;
    type Cursor<'a> = ReadCursor<'a> where Self: 'a;

    fn prepare(&self, table: &Table) -> Result<StorageTable, ExecutionError> {
        self.statement.borrow_mut().prepare_storage(table, Access::Select)
    }

    fn scan<'a>(
        &'a self,
        table: &'a StorageTable,
        selection: ScanBounds,
    ) -> Result<ReadCursor<'a>, ExecutionError> {
        ReadStatement::scan(self, table, selection)
    }
}

impl IndexReader for ReadStatement<'_, '_, '_> {
    type Index = IndexStorage;
    const INVALID_ROW: ExecutionError = ExecutionError::InvalidHandle;

    fn lookup<'a>(
        &'a self,
        table: &'a StorageTable,
        index: &'a IndexStorage,
        key: &Value,
    ) -> Result<ReadCursor<'a>, ExecutionError> {
        self.index(table, index, key)
    }
}

impl AnnReader for ReadStatement<'_, '_, '_> {
    fn ann<'a>(
        &'a self,
        table: &'a Table,
        search: &'a physical_plan::AnnSearch,
    ) -> Result<(Vec<u64>, impl CandidateLookup<Error = ExecutionError> + 'a), ExecutionError> {
        super::ann::open(self, table, search)
    }
}

impl FulltextReader for ReadStatement<'_, '_, '_> {
    fn fulltext<'a>(
        &'a self, table: &'a Table, search: &'a physical_plan::FulltextSearch,
    ) -> Result<impl FulltextSource<Error = ExecutionError> + 'a, ExecutionError> {
        super::fulltext::open(self, table, search)
    }
}

impl PartitionedReader for ReadStatement<'_, '_, '_> {
    const WORKER_UNAVAILABLE: ExecutionError = ExecutionError::Engine(-4153);

    fn layout(storage: &StorageTable) -> &RowLayout {
        &storage.row_layout
    }

    fn snapshot<'a>(
        &'a self,
        table: &'a StorageTable,
    ) -> Result<impl PartitionReader<Error = ExecutionError> + 'a, ExecutionError> {
        let mut code = 0;
        let owner = capture_scan_snapshot(
            point_adapter::statement(&mut self.statement.borrow_mut().inner)
                .as_ref()
                .get_ref(),
            &mut code,
        );
        check_code(code)?;
        if owner.is_null() {
            return Err(ExecutionError::InvalidHandle);
        }
        Ok(PartitionSnapshot {
            owner,
            table,
        })
    }
}

impl ReadCursor<'_> {
    pub(crate) fn advance(&mut self) -> Result<Option<RowRef<'_>>, ExecutionError> {
        if self.done { return Ok(None); }
        let mut found = false;
        check_code(self.raw.pin_mut().advance(&mut found))?;
        self.done = !found || self.point.is_some();
        if !found { return Ok(None); }
        let row = RowRef::new(self.raw.as_ref().ok_or(ExecutionError::InvalidHandle)?, self.layout, self.row_layout);
        if let Some(key) = self.point {
            if row.value(0).map_err(|_| INVALID_PHYSICAL_ROW)? != ValueRef::Signed(key) {
                return Err(INVALID_PHYSICAL_ROW);
            }
        }
        Ok(Some(row))
    }
}

impl Statement<'_, '_> {
    pub(crate) fn read_control<'a>(
        &mut self, deadline: sql_engine::StatementDeadline, closed: Option<&'a AtomicBool>,
        cancelled: Option<&'a AtomicBool>,
    ) -> ReadControl<'a> {
        const SORT_SPILL_LIMIT: u64 = 512 * 1024 * 1024;
        let started = std::time::Instant::now();
        let expires = point_adapter::statement(&mut self.inner).deadline_micros();
        if expires >= deadline.timestamp {
            return ReadControl::new(deadline.instant, cancelled).with_disconnect(closed).with_spill_limit(SORT_SPILL_LIMIT);
        }
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |now| now.as_micros() as i64);
        let remaining = std::time::Duration::from_micros(expires.saturating_sub(now).max(0) as u64);
        ReadControl::transaction_deadline(deadline.instant.min(started + remaining), cancelled).with_disconnect(closed)
            .with_spill_limit(SORT_SPILL_LIMIT)
    }
}

impl<'a, 'txn, 'session> ReadStatement<'a, 'txn, 'session> {
    pub(crate) fn new(statement: &'a mut Statement<'txn, 'session>) -> Self {
        Self { statement: std::cell::RefCell::new(statement) }
    }

    fn open<'s>(&'s self, request: &ScanRequest<'_>, layout: &'s NativeRowLayout, row_layout: &'s RowLayout)
        -> Result<ReadCursor<'s>, ExecutionError>
    {
        let mut code = 0;
        let raw = storage::open_scan(&mut self.statement.borrow_mut().inner, request, layout, &mut code);
        check_code(code)?;
        if raw.is_null() { return Err(ExecutionError::InvalidHandle); }
        let point = match request.scan { Scan::Point(key) => Some(key), _ => None };
        Ok(ReadCursor { raw, layout, row_layout, point, done: false })
    }

    pub(crate) fn scan<'s>(&'s self, storage: &'s StorageTable, selection: ScanBounds) -> Result<ReadCursor<'s>, ExecutionError> {
        let scan = match selection {
            ScanBounds::Full => Scan::All,
            ScanBounds::PrimaryKey(key_value) if signed_value_fits(storage.layout.columns[0].data_type, key_value) =>
                Scan::Point(key_value),
            ScanBounds::PrimaryKey(_) => return Ok(ReadCursor { raw: UniquePtr::null(), layout: &storage.layout, row_layout: &storage.row_layout, point: None, done: true }),
            ScanBounds::PrimaryRange { first, last } => {
                let width = storage.layout.columns[0].data_type.signed_width().ok_or(ExecutionError::InvalidHandle)?;
                let maximum = (width.unsigned_max() >> 1) as i64;
                let (first, last) = (first.max(-maximum - 1), last.min(maximum));
                if first > last {
                    return Ok(ReadCursor { raw: UniquePtr::null(), layout: &storage.layout,
                        row_layout: &storage.row_layout, point: None, done: true });
                }
                Scan::PrimaryRange { first, last }
            }
        };
        let request = ScanRequest {
            table_id: storage.id, tablet_id: storage.tablet_id, catalog_version: storage.catalog_version,
            table_version: storage.table_version, scan,
        };
        self.open(&request, &storage.layout, &storage.row_layout)
    }

    pub(crate) fn index<'s>(&'s self, storage: &StorageTable, index: &'s IndexStorage, value: &Value) -> Result<ReadCursor<'s>, ExecutionError> {
        let key = match value {
            Value::Signed(integer) => {
                if !signed_value_fits(index.layout.columns[0].data_type, *integer) {
                    return Ok(ReadCursor { raw: UniquePtr::null(), layout: &index.layout, row_layout: &index.row_layout, point: None, done: true });
                }
                IndexKey::Signed(*integer)
            }
            Value::Text(bytes, _) | Value::Binary(bytes)
                if matches!(index.layout.columns[0].data_type,
                    NativeColumnType::Varbinary | NativeColumnType::Utf8mb4GeneralCi | NativeColumnType::Utf8mb4CharGeneralCi) => IndexKey::Bytes(bytes),
            _ => return Err(ExecutionError::InvalidHandle),
        };
        let request = ScanRequest {
            table_id: index.fact.id, tablet_id: index.fact.tablet_id, catalog_version: storage.catalog_version,
            table_version: index.fact.version, scan: Scan::Index(IndexRange::prefix(key)),
        };
        self.open(&request, &index.layout, &index.row_layout)
    }
}
