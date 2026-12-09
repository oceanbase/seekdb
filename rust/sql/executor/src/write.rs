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
    write::{WriteOperation, WriteRows},
};
use crate::{ReadControl, ReadInterruption, ScanBounds};
use row_data::{OwnedRow, Row, RowLayout, Value};
use scalar::{Error, EvalContext};

/// Writes through a statement-owned snapshot and savepoint.
pub trait StatementWriter {
    type Storage;
    type Row<'row>: Row;
    type Error: From<Error> + From<ReadInterruption>;

    fn layout(storage: &Self::Storage) -> &RowLayout;
    fn column_id(storage: &Self::Storage, slot: usize) -> u64;

    fn visit(
        &mut self,
        storage: &Self::Storage,
        selection: ScanBounds,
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
    operation: &WriteOperation,
    parameters: &[Value],
    writer: &mut W,
    storage: &W::Storage,
    eval: EvalContext<'_>,
    control: ReadControl<'_>,
) -> Result<(u64, u64), W::Error> {
    control.check()?;
    let eval = EvalContext { control: control.execution(), ..eval };
    match operation {
        WriteOperation::Insert(rows) => {
            let count = rows.len() as u64;
            for (index, assignments) in rows.iter().enumerate() {
                control.check()?;
                let mut row = OwnedRow::nulls(W::layout(storage));
                for assignment in assignments {
                    let value = assignment.value.evaluate_without_row(parameters, eval)
                        .map_err(|error| assignment_error::<W>(storage, assignment.slot, index, error))?;
                    row.set(assignment.slot.0, value).map_err(Error::from)?;
                }
                writer.insert(storage, row.values())?;
            }
            Ok((count, count))
        }
        WriteOperation::Delete(input) => {
            let rows = read_images(input, writer, storage, parameters, eval, control)?;
            let count = rows.len() as u64;
            for row in rows {
                control.check()?;
                writer.delete(storage, row.values())?;
            }
            Ok((count, count))
        }
        WriteOperation::Update { rows, assignments } => {
            let rows = read_images(rows, writer, storage, parameters, eval, control)?;
            let matched = rows.len() as u64;
            let columns = assignments
                .iter()
                .map(|assignment| W::column_id(storage, assignment.slot.0))
                .collect::<Vec<_>>();
            let mut changed = 0;
            for (index, before) in rows.into_iter().enumerate() {
                control.check()?;
                let mut after = before.clone();
                for assignment in assignments {
                    let value = assignment.value.evaluate_row_with_parameters(&after, parameters, eval)
                        .map_err(|error| assignment_error::<W>(storage, assignment.slot, index, error))?;
                    after.set(assignment.slot.0, value).map_err(Error::from)?;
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

fn assignment_error<W: StatementWriter>(
    storage: &W::Storage, slot: scalar::InputSlot, index: usize, error: Error,
) -> Error {
    if matches!(error, Error::InvalidTemporal | Error::UnexpectedTimeZoneTransition)
        && W::layout(storage).column(slot.0).is_some_and(|column| matches!(column.ty, scalar::SqlType::Temporal(_)))
    {
        return Error::InvalidTemporalAssignment { column: W::column_id(storage, slot.0), row: index as u64 + 1 };
    }
    error
}

fn read_images<'a, W: StatementWriter>(
    input: &WriteRows,
    writer: &mut W,
    storage: &'a W::Storage,
    parameters: &[Value],
    eval: EvalContext<'_>,
    control: ReadControl<'_>,
) -> Result<Vec<OwnedRow<'a>>, W::Error> {
    // Release the cursor before applying changes to its source.
    let mut rows = Vec::new();
    let Some(selection) = crate::access::resolve(input.selection, parameters)? else {
        return Ok(rows);
    };
    writer.visit(storage, selection, |row| {
        control.check()?;
        if scalar::matches_filter(&input.condition, &row, parameters, eval)? {
            rows.push(OwnedRow::materialize(W::layout(storage), &row).map_err(Error::from)?);
        }
        Ok(())
    })?;
    Ok(rows)
}
