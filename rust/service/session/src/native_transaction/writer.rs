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
use executor::StatementWriter;

use super::{ExecutionError, RowSelection, Statement, StorageTable};
use crate::native_bridge::ffi::NativeMutation;

pub(crate) struct WriteStatement<'a, 'txn, 'session> {
    pub(crate) statement: &'a mut Statement<'txn, 'session>,
    pub(crate) generate_ids: bool,
    pub(crate) first_insert_id: u64,
}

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
        self.statement.visit_storage(storage, selection, |row| {
            consume(row)?;
            Ok(ControlFlow::Continue(()))
        })
    }

    fn insert(&mut self, storage: &StorageTable, row: &[Value]) -> Result<(), ExecutionError> {
        let key = &storage.layout.columns[0];
        if !self.generate_ids || !key.autoincrement {
            return self.statement.mutate(storage, NativeMutation::Insert, &[], row, &[]);
        }
        let explicit = match row[0] {
            Value::Null | Value::Signed(0) => None,
            Value::Signed(value) if value > 0 => Some(value as u64),
            _ => return self.statement.mutate(storage, NativeMutation::Insert, &[], row, &[]),
        };
        let width = key.data_type.signed_width().ok_or(ExecutionError::InvalidHandle)?;
        let deadline = table_access::point_adapter::statement(&mut self.statement.inner).deadline_micros();
        let value = table_access::auto_increment::advance(
            storage.id, key.id, explicit, width.unsigned_max() >> 1, deadline,
        ).map_err(|error| ExecutionError::Engine(error.code()))?;
        if explicit.is_some() {
            return self.statement.mutate(storage, NativeMutation::Insert, &[], row, &[]);
        }
        let mut row = row.to_vec();
        row[0] = Value::Signed(value as i64);
        self.statement.mutate(storage, NativeMutation::Insert, &[], &row, &[])?;
        if self.first_insert_id == 0 {
            self.first_insert_id = value;
        }
        Ok(())
    }

    fn delete(&mut self, storage: &StorageTable, row: &[Value]) -> Result<(), ExecutionError> {
        self.statement
            .mutate(storage, NativeMutation::Delete, row, &[], &[])
    }

    fn update(
        &mut self,
        storage: &StorageTable,
        before: &[Value],
        after: &[Value],
        columns: &[u64],
    ) -> Result<(), ExecutionError> {
        self.statement
            .mutate(storage, NativeMutation::Update, before, after, columns)
    }
}
