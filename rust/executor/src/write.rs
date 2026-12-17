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
    write::{WriteOperation, WriteRows},
};
use crate::{ExecContext, ReadInterruption, ScanBounds};
use values::{Row, RowAccess, ScalarValue};
use sql_types::RowLayout;
use scalar::{AssignmentSite, Error, EvalContext};

/// Writes through a statement-owned snapshot and savepoint.
pub trait StatementWriter {
    type Storage;
    type Row<'row>: RowAccess;
    type Error: From<Error> + From<ReadInterruption>;

    fn layout(storage: &Self::Storage) -> &RowLayout;
    fn primary_slot(storage: &Self::Storage) -> usize;
    fn column_id(storage: &Self::Storage, slot: usize) -> u64;

    fn visit(
        &mut self,
        storage: &Self::Storage,
        selection: ScanBounds,
        consume: impl FnMut(Self::Row<'_>) -> Result<(), Self::Error>,
    ) -> Result<(), Self::Error>;

    fn insert(&mut self, storage: &Self::Storage, row: &[ScalarValue]) -> Result<(), Self::Error>;
    fn delete(&mut self, storage: &Self::Storage, row: &[ScalarValue]) -> Result<(), Self::Error>;
    fn update(
        &mut self,
        storage: &Self::Storage,
        before: &[ScalarValue],
        after: &[ScalarValue],
        columns: &[u64],
    ) -> Result<(), Self::Error>;
}

/// Pull one row at a time so an error assigning row N precedes any
/// evaluation or side effects of row N+1. The caller owns the statement.
pub fn insert_from_query<W: StatementWriter>(
    writer: &mut W,
    storage: &W::Storage,
    assignments: &[crate::plan::write::Assignment],
    mut batches: crate::QueryBatches<'_, W::Error>,
    eval: EvalContext<'_>,
    control: ExecContext<'_>,
) -> Result<u64, W::Error> {
    let execution = control.execution();
    let eval = eval.with_control(&execution);
    let mut count = 0;
    while let Some(rows) = batches.next_batch(std::num::NonZeroUsize::MIN)? {
        for row in rows {
            control.check()?;
            count += 1;
            insert_row(writer, storage, assignments, &row, &[], count, eval)?;
        }
    }
    Ok(count)
}

fn insert_row<W: StatementWriter>(
    writer: &mut W, storage: &W::Storage,
    assignments: &[crate::plan::write::Assignment], input: &[ScalarValue],
    parameters: &[ScalarValue], number: u64, eval: EvalContext<'_>,
) -> Result<(), W::Error> {
    let layout = W::layout(storage);
    let mut row = Row::nulls(layout);
    for assignment in assignments {
        let slot = assignment.slot.0;
        let assignment_site = Some(AssignmentSite { column: W::column_id(storage, slot), row: number });
        let value = assignment.value.evaluate_with_values(input, parameters, EvalContext { assignment_site, ..eval })?;
        row.set_with_layout(layout, slot, value).map_err(Error::from)?;
    }
    writer.insert(storage, row.values())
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
    let execution = control.execution();
    let eval = eval.with_control(&execution);
    match operation {
        WriteOperation::Insert(rows) => {
            let count = rows.len() as u64;
            for (index, assignments) in rows.iter().enumerate() {
                control.check()?;
                insert_row(writer, storage, assignments, &[], parameters, index as u64 + 1, eval)?;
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
            let layout = W::layout(storage);
            let mut changed = 0;
            for (index, before) in rows.into_iter().enumerate() {
                control.check()?;
                let mut after = before.clone();
                for (assignment, &column) in assignments.iter().zip(&columns) {
                    let assignment_site = Some(AssignmentSite { column, row: index as u64 + 1 });
                    let value = assignment.value.evaluate_row_with_parameters(&after, parameters, EvalContext { assignment_site, ..eval })?;
                    after.set_with_layout(layout, assignment.slot.0, value).map_err(Error::from)?;
                }
                let (before, after) = (before.values(), after.values());
                changed += u64::from(before != after);
                let key = W::primary_slot(storage);
                if before[key] == after[key] {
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
