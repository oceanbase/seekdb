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

use super::{check_code, storage::RowRef, ExecutionError, Statement, StorageTable};
use crate::native_bridge::ffi::{capture_scan_snapshot, ScanSnapshot};
use sql_executor::{with_partitions, BatchSource, Scan};
use sql_scalar::OwnedRow;
use std::sync::atomic::{AtomicBool, Ordering};
use table_access::point_adapter;

// The C++ object owns a copy of the statement snapshot, sequence and deadline.
// open_partition reads these fields and allocates a separate cursor on each worker.
// Scoped workers finish before the calling statement can be used again.
unsafe impl Sync for ScanSnapshot {}

impl Statement<'_, '_> {
    pub(crate) fn with_parallel_scan<'a, T>(
        &mut self,
        storage: &'a StorageTable,
        closed: Option<&AtomicBool>,
        run: impl FnOnce(
            &mut dyn BatchSource<Row = OwnedRow<'a>, Error = ExecutionError>,
        ) -> Result<T, ExecutionError>,
    ) -> Result<T, ExecutionError> {
        let mut code = 0;
        let owner = capture_scan_snapshot(
            point_adapter::statement(&mut self.inner).as_ref().get_ref(),
            &mut code,
        );
        check_code(code)?;
        let snapshot = owner.as_ref().ok_or(ExecutionError::InvalidHandle)?;
        with_partitions(
            [(i64::MIN, -1), (0, i64::MAX)],
            |(first, last), cancelled| {
                let mut code = 0;
                let mut cursor = snapshot.open_partition(
                    storage.id,
                    storage.tablet_id,
                    storage.catalog_version,
                    storage.table_version,
                    &storage.layout,
                    first,
                    last,
                    &mut code,
                );
                check_code(code)?;
                if cursor.is_null() {
                    return Err(ExecutionError::InvalidHandle);
                }
                let mut exhausted = false;
                Ok(Scan(move || {
                    if crate::native_connection::disconnected(closed) {
                        return Err(ExecutionError::Engine(
                            crate::native_connection::QUERY_INTERRUPTED,
                        ));
                    }
                    if exhausted || cancelled.load(Ordering::Acquire) {
                        return Ok(None);
                    }
                    let mut found = false;
                    check_code(cursor.pin_mut().advance(&mut found))?;
                    if !found {
                        exhausted = true;
                        return Ok(None);
                    }
                    let row = RowRef::new(
                        cursor.as_ref().unwrap(),
                        &storage.layout,
                        &storage.row_layout,
                    );
                    OwnedRow::materialize(&storage.row_layout, &row)
                        .map(Some)
                        .map_err(crate::native_query::scalar_error)
                }))
            },
            ExecutionError::Engine(-4153),
            run,
        )
    }
}
