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
    write::{Assignment, WriteOperation, WriteRows, WriteValue},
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

    fn insert(&mut self, storage: &Self::Storage, row: &[ScalarValue], on_conflict_do_nothing: bool)
        -> Result<bool, Self::Error>;
    fn delete(&mut self, storage: &Self::Storage, row: &[ScalarValue]) -> Result<bool, Self::Error>;
    fn update(
        &mut self,
        storage: &Self::Storage,
        before: &[ScalarValue],
        after: &[ScalarValue],
        columns: &[u64],
    ) -> Result<bool, Self::Error>;
}

// INSERT has no input tuple, so a subscripted target starts at NULL even
// if the column has a default. UPDATE evaluates every expression on the old row.
fn evaluate_assignment<W: StatementWriter>(
    writer: &W,
    storage: &W::Storage,
    assignment: &Assignment,
    before: Option<&Row>,
    parameters: &[ScalarValue],
    context: EvalContext<'_>,
) -> Result<ScalarValue, W::Error> {
    let evaluate = |expr: &scalar::PhysicalExpr| match before {
        Some(row) => expr.evaluate_row_with_parameters(row, parameters, context),
        None => expr.evaluate_without_row(parameters, context),
    };
    match &assignment.value {
        WriteValue::NextValue => writer.next_value(storage, assignment.slot.0),
        WriteValue::Expression(value) => Ok(evaluate(value)?),
        WriteValue::ArrayElements { ty, changes } => {
            let base = match before {
                Some(row) => row.values().get(assignment.slot.0).ok_or(Error::InvalidProgram)?,
                None => &ScalarValue::NULL,
            };
            let edits = changes.iter().map(|[key, value]| Ok((evaluate(key)?, evaluate(value)?)));
            Ok(scalar::assign_array(base, *ty, W::MAX_ROW_BYTES, edits)?)
        }
    }
}

pub fn execute_write<W: StatementWriter>(
    operation: &WriteOperation,
    parameters: &[ScalarValue],
    writer: &mut W,
    storage: &W::Storage,
    eval: EvalContext<'_>,
    control: ExecContext<'_>,
) -> Result<(u64, u64), W::Error> {
    execute_write_checked(operation, parameters, writer, storage, eval, control, |_, _| Ok(true))
}

/// A conflict action must lock the existing row before checking its guard,
/// and skip assignment evaluation altogether if the guard is false.
pub fn execute_write_checked<W: StatementWriter>(
    operation: &WriteOperation, parameters: &[ScalarValue], writer: &mut W,
    storage: &W::Storage, eval: EvalContext<'_>, control: ExecContext<'_>,
    mut before_update: impl FnMut(&mut W, &Row) -> Result<bool, W::Error>,
) -> Result<(u64, u64), W::Error> {
    control.check()?;
    let execution = control.execution();
    let eval = eval.with_control(&execution);
    match operation {
        WriteOperation::Insert { rows, on_conflict_do_nothing } => {
            execute_insert(rows, parameters, writer, storage, eval, control,
                |writer, row| writer.insert(storage, row, *on_conflict_do_nothing))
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
            let mut matched = 0;
            let columns = assignments
                .iter()
                .map(|assignment| W::column_id(storage, assignment.slot.0))
                .collect::<Vec<_>>();
            let layout = W::layout(storage);
            let mut changed = 0;
            for (index, before) in rows.into_iter().enumerate() {
                control.check()?;
                if !before_update(writer, &before)? { continue; }
                let mut after = before.clone();
                for (assignment, &column) in assignments.iter().zip(&columns) {
                    let assignment_site = Some(AssignmentSite { column, row: index as u64 + 1 });
                    let value = match &assignment.value {
                        WriteValue::NextValue => writer.next_value(storage, assignment.slot.0)?,
                        // All right-hand sides in a PostgreSQL SET list read the
                        // same old row, including ON CONFLICT DO UPDATE.
                        WriteValue::Expression(value) => value.evaluate_row_with_parameters(&before, parameters, EvalContext { assignment_site, ..eval })?,
                    };
                    after.set_with_layout(layout, assignment.slot.0, value).map_err(Error::from)?;
                }
                let (before, after) = (before.values(), after.values());
                if writer.update(storage, before, after, &columns)? {
                    matched += 1;
                    changed += u64::from(before != after);
                }
            }
            Ok((matched, changed))
        }
    }
}

/// Evaluate VALUES and defaults exactly once before choosing a conflict action.
pub fn execute_insert<W: StatementWriter>(
    rows: &[Vec<crate::plan::write::Assignment>],
    parameters: &[ScalarValue],
    writer: &mut W,
    storage: &W::Storage,
    eval: EvalContext<'_>,
    control: ExecContext<'_>,
    mut consume: impl FnMut(&mut W, &[ScalarValue]) -> Result<bool, W::Error>,
) -> Result<(u64, u64), W::Error> {
    let eval = EvalContext { control: control.execution(), ..eval };
    let mut count = 0;
    let layout = W::layout(storage);
    for (index, assignments) in rows.iter().enumerate() {
        control.check()?;
        let mut row = Row::nulls(layout);
        for assignment in assignments {
            let assignment_site = Some(AssignmentSite { column: W::column_id(storage, assignment.slot.0), row: index as u64 + 1 });
            let value = match &assignment.value {
                WriteValue::NextValue => writer.next_value(storage, assignment.slot.0)?,
                WriteValue::Expression(value) => value.evaluate_without_row(parameters, EvalContext { assignment_site, ..eval })?,
            };
            row.set_with_layout(layout, assignment.slot.0, value).map_err(Error::from)?;
        }
        count += u64::from(consume(writer, row.values())?);
    }
    Ok((count, count))
}

fn read_images<W: StatementWriter>(
    input: &WriteRows,
    writer: &mut W,
    storage: &W::Storage,
    parameters: &[ScalarValue],
    eval: EvalContext<'_>,
    control: ExecContext<'_>,
) -> Result<Vec<Row>, W::Error> {
    let condition = scalar::bind_filter_constants(&input.condition, parameters, eval)?;
    // Release the cursor before applying changes to its source.
    let mut rows = Vec::new();
    let Some(selection) = crate::access::resolve(input.selection, parameters)? else {
        return Ok(rows);
    };
    writer.visit(storage, selection, |row| {
        control.check()?;
        if scalar::matches_filter(&condition, &row, parameters, eval)? {
            rows.push(Row::materialize(W::layout(storage), &row).map_err(Error::from)?);
        }
        Ok(())
    })?;
    Ok(rows)
}
