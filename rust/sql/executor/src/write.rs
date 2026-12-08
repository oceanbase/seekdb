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

use physical_plan::{
    write::{PhysicalWrite, WriteOperation, WriteRows},
    RowSelection,
};
use row_data::{OwnedRow, Row, RowLayout, Value};
use scalar::{Error, Program};

/// Writes through a statement-owned snapshot and savepoint.
pub trait StatementWriter {
    type Storage;
    type Row<'row>: Row;
    type Error: From<Error>;

    fn layout(storage: &Self::Storage) -> &RowLayout;
    fn column_id(storage: &Self::Storage, slot: usize) -> u64;

    fn visit(
        &mut self,
        storage: &Self::Storage,
        selection: RowSelection,
        consume: impl FnMut(Self::Row<'_>) -> Result<(), Self::Error>,
    ) -> Result<(), Self::Error>;

    fn insert(&mut self, storage: &Self::Storage, row: &[Value]) -> Result<(), Self::Error>;
    fn delete(&mut self, storage: &Self::Storage, row: &[Value]) -> Result<(), Self::Error>;
    fn update(
        &mut self,
        storage: &Self::Storage,
        before: &[Value],
        after: &[Value],
        columns: &[u64],
    ) -> Result<(), Self::Error>;
}

pub fn execute_write<W: StatementWriter>(
    plan: &PhysicalWrite,
    parameters: &[Value],
    writer: &mut W,
    storage: &W::Storage,
) -> Result<(u64, u64), W::Error> {
    let PhysicalWrite { program, operation } = plan;
    match operation {
        WriteOperation::Insert(rows) => {
            let count = rows.len() as u64;
            for assignments in rows {
                let mut row = OwnedRow::nulls(W::layout(storage));
                for assignment in assignments {
                    let value = program.evaluate_without_row(assignment.value, parameters)?;
                    row.set(assignment.slot, value).map_err(Error::from)?;
                }
                writer.insert(storage, row.values())?;
            }
            Ok((count, count))
        }
        WriteOperation::Delete(input) => {
            let rows = read_images(program, input, writer, storage, parameters)?;
            let count = rows.len() as u64;
            for row in rows {
                writer.delete(storage, row.values())?;
            }
            Ok((count, count))
        }
        WriteOperation::Update { rows, assignments } => {
            let rows = read_images(program, rows, writer, storage, parameters)?;
            let matched = rows.len() as u64;
            let columns = assignments
                .iter()
                .map(|assignment| W::column_id(storage, assignment.slot))
                .collect::<Vec<_>>();
            let mut changed = 0;
            for before in rows {
                let mut after = before.clone();
                for assignment in assignments {
                    let value = program.evaluate_row_with_parameters(assignment.value, &after, parameters)?;
                    after.set(assignment.slot, value).map_err(Error::from)?;
                }
                let (before, after) = (before.values(), after.values());
                changed += u64::from(before != after);
                if before[0] == after[0] {
                    writer.update(storage, before, after, &columns)?;
                } else {
                    writer.delete(storage, before)?;
                    writer.insert(storage, after)?;
                }
            }
            Ok((matched, changed))
        }
    }
}

fn read_images<'a, W: StatementWriter>(
    program: &Program,
    input: &WriteRows,
    writer: &mut W,
    storage: &'a W::Storage,
    parameters: &[Value],
) -> Result<Vec<OwnedRow<'a>>, W::Error> {
    // Release the cursor before applying changes to its source.
    let mut rows = Vec::new();
    let Some(selection) = crate::access::resolve(input.selection, parameters)? else {
        return Ok(rows);
    };
    writer.visit(storage, selection, |row| {
        if program.matches_filter_with_parameters(&input.condition, &row, parameters)? {
            rows.push(OwnedRow::materialize(W::layout(storage), &row).map_err(Error::from)?);
        }
        Ok(())
    })?;
    Ok(rows)
}
