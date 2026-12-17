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

use crate::plan::{
    write::{WriteOperation, WriteRows, WriteValue},
};
use crate::{ExecContext, ReadInterruption, ScanBounds};
use values::{Row, RowAccess, ScalarValue};
use sql_types::RowLayout;
use scalar::{AssignmentSite, Error, EvalContext};

/// Writes through a statement-owned snapshot and savepoint.
pub trait StatementWriter {
    type Storage;
    /// Bound sparse updates before expanding an array to fill missing slots.
    const MAX_ROW_BYTES: usize;
    type Row<'row>: RowAccess;
    type Error: From<Error> + From<ReadInterruption>;

    fn layout(storage: &Self::Storage) -> &RowLayout;
    fn column_id(storage: &Self::Storage, slot: usize) -> u64;

    fn next_value(&self, storage: &Self::Storage, slot: usize) -> Result<ScalarValue, Self::Error>;

    fn visit(
        &mut self,
        storage: &Self::Storage,
        selection: ScanBounds,
        consume: impl FnMut(Self::Row<'_>) -> Result<(), Self::Error>,
    ) -> Result<(), Self::Error>;

    fn insert(&mut self, storage: &Self::Storage, row: &[ScalarValue]) -> Result<(), Self::Error>;
    fn delete(&mut self, storage: &Self::Storage, row: &[ScalarValue]) -> Result<bool, Self::Error>;
    fn update(
        &mut self,
        storage: &Self::Storage,
        before: &[ScalarValue],
        after: &[ScalarValue],
        columns: &[u64],
    ) -> Result<(), Self::Error>;
}

pub fn execute_write<W: StatementWriter>(
    operation: &WriteOperation,
    parameters: &[ScalarValue],
    writer: &mut W,
    storage: &W::Storage,
    eval: EvalContext<'_>,
    control: ExecContext<'_>,
) -> Result<(u64, u64), W::Error> {
    control.check()?;
    let eval = EvalContext { control: control.execution(), ..eval };
    match operation {
        WriteOperation::Insert(rows) => {
            let count = rows.len() as u64;
            let layout = W::layout(storage);
            for (index, assignments) in rows.iter().enumerate() {
                control.check()?;
                let mut row = Row::nulls(layout);
                for assignment in assignments {
                    let assignment_site = Some(AssignmentSite { column: W::column_id(storage, assignment.slot.0), row: index as u64 + 1 });
                    let value = match &assignment.value {
                        WriteValue::NextValue => writer.next_value(storage, assignment.slot.0)?,
                        WriteValue::ArrayElements { .. } => return Err(Error::InvalidProgram.into()),
                        WriteValue::Expression(value) => value.evaluate_without_row(parameters, EvalContext { assignment_site, ..eval })?,
                    };
                    row.set_with_layout(layout, assignment.slot.0, value).map_err(Error::from)?;
                }
                writer.insert(storage, row.values())?;
            }
            Ok((count, count))
        }
        WriteOperation::Delete(input) => {
            let rows = read_images(input, writer, storage, parameters, eval, control)?;
            let matched = rows.len() as u64;
            let mut deleted = 0;
            for row in rows {
                control.check()?;
                deleted += u64::from(writer.delete(storage, row.values())?);
            }
            Ok((matched, deleted))
        }
        WriteOperation::Update { rows, assignments } => {
            let rows = read_images(rows, writer, storage, parameters, eval, control)?;
            let matched = rows.len() as u64;
            let columns = assignments
                .iter()
                .map(|assignment| W::column_id(storage, assignment.slot.0))
                .collect::<Vec<_>>();
            let layout = W::layout(storage);
            let mut changed = 0;
            for (index, before) in rows.into_iter().enumerate() {
                control.check()?;
                let mut after = before.clone();
                for (assignment, &column) in assignments.iter().zip(&columns) {
                    let assignment_site = Some(AssignmentSite { column, row: index as u64 + 1 });
                    // All right-hand sides and subscripts use the statement's
                    // original row, including repeated writes to one array.
                    let context = EvalContext { assignment_site, ..eval };
                    let value = match &assignment.value {
                        WriteValue::NextValue => writer.next_value(storage, assignment.slot.0)?,
                        WriteValue::Expression(value) => value.evaluate_row_with_parameters(&before, parameters, context)?,
                        WriteValue::ArrayElements { ty, changes } => {
                            let base = before.values().get(assignment.slot.0).ok_or(Error::InvalidProgram)?;
                            scalar::assign_array(base, *ty, W::MAX_ROW_BYTES, changes.iter().map(|[index, value]| {
                                Ok((
                                    index.evaluate_row_with_parameters(&before, parameters, context)?,
                                    value.evaluate_row_with_parameters(&before, parameters, context)?,
                                ))
                            }))?
                        }
                    };
                    after.set_with_layout(layout, assignment.slot.0, value).map_err(Error::from)?;
                }
                let (before, after) = (before.values(), after.values());
                changed += u64::from(before != after);
                writer.update(storage, before, after, &columns)?;
            }
            Ok((matched, changed))
        }
    }
}

fn read_images<W: StatementWriter>(
    input: &WriteRows,
    writer: &mut W,
    storage: &W::Storage,
    parameters: &[ScalarValue],
    eval: EvalContext<'_>,
    control: ExecContext<'_>,
) -> Result<Vec<Row>, W::Error> {
    // Release the cursor before applying changes to its source.
    let mut rows = Vec::new();
    let Some(selection) = crate::access::resolve(input.selection, parameters)? else {
        return Ok(rows);
    };
    writer.visit(storage, selection, |row| {
        control.check()?;
        if scalar::matches_filter(&input.condition, &row, parameters, eval)? {
            rows.push(Row::materialize(W::layout(storage), &row).map_err(Error::from)?);
        }
        Ok(())
    })?;
    Ok(rows)
}
