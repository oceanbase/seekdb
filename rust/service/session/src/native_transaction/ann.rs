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

use cxx::UniquePtr;
use physical_plan::AnnSearch;
use row_data::Value;
use sql_executor::CandidateLookup;
use std::sync::atomic::AtomicBool;
use table_access::point_adapter;

use crate::native_bridge::ffi::{open_native_ann, NativeAnnRequest, NativeAnnScan, NativeIntegerRow};
use crate::native_catalog::{Access, Table};
use super::{check_code, ExecutionError, ReadStatement};

struct AnnLookup<'a> {
    scan: UniquePtr<NativeAnnScan>,
    closed: Option<&'a AtomicBool>,
}

impl CandidateLookup for AnnLookup<'_> {
    type Error = ExecutionError;

    fn lookup(&mut self, key: u64) -> Result<Option<Value>, ExecutionError> {
        let mut row = NativeIntegerRow { value: 0, is_null: false };
        let mut found = false;
        check_code(self.scan.pin_mut().lookup(key, &mut row, &mut found))?;
        Ok(found.then(|| if row.is_null { Value::Null } else { Value::Signed(row.value) }))
    }

    fn check_cancelled(&self) -> Result<(), ExecutionError> {
        if crate::native_connection::disconnected(self.closed) {
            Err(ExecutionError::Engine(crate::native_connection::QUERY_INTERRUPTED))
        } else {
            Ok(())
        }
    }
}

pub(super) fn open<'a>(
    reader: &'a ReadStatement<'_, '_, '_>,
    table: &Table,
    search: &AnnSearch,
    count: u64,
) -> Result<(Vec<u64>, impl CandidateLookup<Error = ExecutionError> + 'a), ExecutionError> {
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
    let mut candidates = Vec::new();
    let mut code = 0;
    let scan = open_native_ann(point_adapter::statement(&mut statement.inner), &request, &mut candidates, &mut code);
    check_code(code)?;
    if scan.is_null() {
        return Err(ExecutionError::InvalidHandle);
    }
    Ok((candidates, AnnLookup { scan, closed: reader.closed }))
}
