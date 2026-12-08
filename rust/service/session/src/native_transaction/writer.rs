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

use std::ops::ControlFlow;

use row_data::{RowLayout, Value};
use sql_executor::StatementWriter;

use super::{ExecutionError, RowSelection, Statement, StorageTable};
use crate::native_bridge::ffi::NativeMutation;

pub(crate) struct WriteStatement<'a, 'txn, 'session>(pub(crate) &'a mut Statement<'txn, 'session>);

impl StatementWriter for WriteStatement<'_, '_, '_> {
    type Storage = StorageTable;
    type Row<'row> = super::storage::RowRef<'row>;
    type Error = ExecutionError;

    fn layout(storage: &StorageTable) -> &RowLayout {
        storage.row_layout()
    }

    fn column_id(storage: &StorageTable, slot: usize) -> u64 {
        storage.column_id(slot)
    }

    fn visit(
        &mut self,
        storage: &StorageTable,
        selection: RowSelection,
        mut consume: impl FnMut(Self::Row<'_>) -> Result<(), ExecutionError>,
    ) -> Result<(), ExecutionError> {
        self.0.visit_storage(storage, selection, |row| {
            consume(row)?;
            Ok(ControlFlow::Continue(()))
        })
    }

    fn insert(&mut self, storage: &StorageTable, row: &[Value]) -> Result<(), ExecutionError> {
        self.0
            .mutate(storage, NativeMutation::Insert, &[], row, &[])
    }

    fn delete(&mut self, storage: &StorageTable, row: &[Value]) -> Result<(), ExecutionError> {
        self.0
            .mutate(storage, NativeMutation::Delete, row, &[], &[])
    }

    fn update(
        &mut self,
        storage: &StorageTable,
        before: &[Value],
        after: &[Value],
        columns: &[u64],
    ) -> Result<(), ExecutionError> {
        self.0
            .mutate(storage, NativeMutation::Update, before, after, columns)
    }
}
