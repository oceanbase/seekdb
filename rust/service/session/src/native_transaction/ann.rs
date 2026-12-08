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

use physical_plan::AnnSearch;
use row_data::{OwnedRow, Row, RowLayout, Value};
use sql_executor::Cursor;
use std::sync::atomic::AtomicBool;
use table_access::point_adapter;

use crate::native_bridge::ffi::{native_ann_read, NativeAnnRequest, NativeIntegerRow};
use crate::native_catalog::{Access, Table};
use super::{check_code, ExecutionError, ReadStatement, INVALID_PHYSICAL_ROW};

struct AnnCursor<'a> {
    rows: std::vec::IntoIter<NativeIntegerRow>,
    layout: &'a RowLayout,
    closed: Option<&'a AtomicBool>,
}

impl Cursor for AnnCursor<'_> {
    type Error = ExecutionError;

    fn advance(&mut self) -> Result<Option<impl Row + '_>, ExecutionError> {
        if crate::native_connection::disconnected(self.closed) {
            return Err(ExecutionError::Engine(crate::native_connection::QUERY_INTERRUPTED));
        }
        self.rows.next().map(|row| {
            let value = if row.is_null { Value::Null } else { Value::Signed(row.value) };
            OwnedRow::new(self.layout, vec![value]).map_err(|_| INVALID_PHYSICAL_ROW)
        }).transpose()
    }
}

pub(super) fn open<'a>(
    reader: &'a ReadStatement<'_, '_, '_>,
    table: &Table,
    search: &AnnSearch,
    layout: &'a RowLayout,
    count: u64,
) -> Result<impl Cursor<Error = ExecutionError> + 'a, ExecutionError> {
    let mut statement = reader.statement.borrow_mut();
    statement.validate(table, Access::Select)?;
    let request = NativeAnnRequest {
        table: table.id(),
        table_version: table.version(),
        catalog_version: table.catalog_version(),
        index: search.index_id,
        index_version: search.index_version,
        projection: search.output_column,
        vector: &search.vector,
        ef_search: search.ef_search.unwrap_or_default(),
        count: u32::try_from(count).map_err(|_| ExecutionError::InvalidHandle)?,
    };
    let mut rows = Vec::new();
    check_code(native_ann_read(point_adapter::statement(&mut statement.inner), &request, &mut rows))?;
    Ok(AnnCursor { rows: rows.into_iter(), layout, closed: reader.closed })
}
