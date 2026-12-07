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
    check_code, ExecutionError, IndexStorage, ReadCursor, ReadStatement, RowSelection, StorageTable,
};
use crate::native_bridge::ffi::{capture_scan_snapshot, ScanSnapshot};
use crate::native_catalog::{Access, Table};
use cxx::UniquePtr;
use row_data::{Row, RowLayout, Value};
use sql_executor::{Cursor, PartitionReader, StatementReader};
use std::ops::RangeInclusive;
use std::sync::atomic::AtomicBool;
use table_access::point_adapter;

// The C++ object owns an immutable copy of the statement snapshot, sequence and deadline.
// Each worker opens and drops its own cursor before the borrowed statement can end.
unsafe impl Sync for ScanSnapshot {}

struct PartitionSnapshot<'a> {
    owner: UniquePtr<ScanSnapshot>,
    table: &'a StorageTable,
    closed: Option<&'a AtomicBool>,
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
            closed: self.closed,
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

impl StatementReader for ReadStatement<'_, '_, '_> {
    type Table = Table;
    type Storage = StorageTable;
    type Index = IndexStorage;
    type Cursor<'a>
        = ReadCursor<'a>
    where
        Self: 'a;
    type Error = ExecutionError;
    const INVALID_ROW: ExecutionError = ExecutionError::InvalidHandle;
    const WORKER_UNAVAILABLE: ExecutionError = ExecutionError::Engine(-4153);

    fn prepare(&mut self, table: &Table) -> Result<StorageTable, ExecutionError> {
        let statement = self.statement.get_mut();
        match self.prepared_layout {
            Some(layout) => statement.prepare_point_storage(table, layout),
            None => statement.prepare_storage(table, Access::Select),
        }
    }

    fn layout(storage: &StorageTable) -> &RowLayout {
        &storage.row_layout
    }

    fn scan<'a>(
        &'a self,
        table: &'a StorageTable,
        selection: RowSelection,
    ) -> Result<ReadCursor<'a>, ExecutionError> {
        ReadStatement::scan(self, table, selection)
    }

    fn lookup<'a>(
        &'a self,
        table: &'a StorageTable,
        index: &'a IndexStorage,
        key: &Value,
    ) -> Result<ReadCursor<'a>, ExecutionError> {
        self.index(table, index, key)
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
            closed: self.closed,
        })
    }
}
