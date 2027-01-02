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

use physical_plan::write::{Assignment, WriteOperation, WriteRows, WriteValue};
use crate::operator::{ExecContext, ReadInterruption, ScanBounds};
use values::{Row, RowAccess, ScalarValue};
use sql_types::RowLayout;
use physical_expr::{AssignmentSite, Error, EvalContext};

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

    /// A partitioned storage cursor can snapshot the running totals at
    /// leaf boundaries. Non-partitioned writers need only the final total.
    fn visit_images(
        &mut self,
        storage: &Self::Storage,
        selection: ScanBounds,
        _sample: Option<&std::cell::Cell<ImageStats>>,
        consume: impl FnMut(Self::Row<'_>) -> Result<(), Self::Error>,
    ) -> Result<(), Self::Error> {
        self.visit(storage, selection, consume)
    }

    /// The entire input batch reached the consumer, including rows
    /// suppressed by BEFORE triggers or conflict handling.
    fn finish_insert(&mut self, _inputs: usize) {}

    fn image_stats(&self) -> Option<&std::cell::Cell<ImageStats>> { None }

    fn prepare_insert(&mut self, _storage: &Self::Storage, _rows: usize) -> Result<(), Self::Error> {
        Ok(())
    }

    fn insert(&mut self, storage: &Self::Storage, row: &[ScalarValue], on_conflict_do_nothing: bool)
        -> Result<bool, Self::Error>;
    fn order_deletes(&self, _storage: &Self::Storage, _rows: &mut [Row]) -> Result<(), Self::Error> { Ok(()) }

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
    expressions: &physical_expr::ExpressionRow<'_>,
) -> Result<ScalarValue, W::Error> {
    let evaluate = |expr: &physical_expr::PhysicalExpr| {
        let (slot, value) = expressions.evaluate_output_with_values(
            expr,
            |input| before.and_then(|row| row.values().get(input.0)).ok_or(Error::MissingInput),
            parameters,
            context,
        )?;
        if slot != assignment.slot.0 {
            return Err(Error::InvalidProgram);
        }
        Ok(value)
    };
    match &assignment.value {
        WriteValue::NextValue => writer.next_value(storage, assignment.slot.0),
        WriteValue::Expression(value) => Ok(evaluate(value)?),
        WriteValue::Partial(changes) => {
            let base = match before {
                Some(row) => row.values().get(assignment.slot.0).ok_or(Error::InvalidProgram)?,
                None => &ScalarValue::NULL,
            };
            Ok(physical_expr::record::assign(base, changes, W::MAX_ROW_BYTES, |expr| evaluate(expr))?)
        }
    }
}

/// Materializing a writable CTE may pause between two RETURNING rows.
/// Keep the original ordinal for assignment diagnostics and never scan or
/// evaluate the row predicate again when execution resumes.
#[derive(Clone, Copy, Default)]
pub enum WriteBatch<'a> {
    #[default]
    All,
    Empty,
    Values(usize),
    /// Each source row supplies parameters for the same INSERT template.
    Source(&'a [Vec<ScalarValue>]),
    Image(usize, &'a Row),
}

impl WriteBatch<'_> {
    fn images<W: StatementWriter>(
        self, input: &WriteRows, writer: &mut W, storage: &W::Storage,
        parameters: &[ScalarValue], eval: EvalContext<'_>, control: ExecContext<'_>,
    ) -> Result<(usize, Vec<Row>), W::Error> {
        match self {
            Self::All => Ok((0, read_images(input, writer, storage, parameters, eval, control)?)),
            Self::Image(index, image) => Ok((index, vec![image.clone()])),
            _ => Err(Error::InvalidProgram.into()),
        }
    }
}

/// One activation owns the statement writer borrow. A suspended writable
/// CTE hands the next activation its original ordinal and before image.
pub struct WriteState<'a, W: StatementWriter> {
    pub operation: &'a WriteOperation,
    pub writer: &'a mut W,
    pub storage: &'a W::Storage,
    pub eval: EvalContext<'a>,
    pub control: ExecContext<'a>,
}

impl<W: StatementWriter> WriteState<'_, W> {
    pub fn execute(self, parameters: &[ScalarValue], batch: WriteBatch<'_>) -> Result<(u64, u64), W::Error> {
        self.execute_checked(parameters, batch, |_, _| Ok(true))
    }

    /// A conflict action must lock the existing row before checking its guard.
    /// A rejected row must not evaluate any assignments.
    pub fn execute_checked(
        self, parameters: &[ScalarValue], batch: WriteBatch<'_>,
        mut before_update: impl FnMut(&mut W, &Row) -> Result<bool, W::Error>,
    ) -> Result<(u64, u64), W::Error> {
        let Self { operation, writer, storage, eval, control } = self;
        control.check()?;
        if matches!(batch, WriteBatch::Empty) { return Ok((0, 0)); }
        let execution = control.execution();
        let eval = eval.with_control(&execution);
        match operation {
            WriteOperation::Insert { rows, on_conflict_do_nothing, layout } => {
                let (offset, rows, source) = match batch {
                    WriteBatch::All => (0, rows.as_slice(), None),
                    WriteBatch::Values(index) => (index, std::slice::from_ref(rows.get(index).ok_or(Error::InvalidProgram)?), None),
                    WriteBatch::Source(inputs) if rows.len() == 1 => (0, rows.as_slice(), Some(inputs)),
                    _ => return Err(Error::InvalidProgram.into()),
                };
                insert_rows(rows, &layout.workspace(0), offset, parameters, source, writer, storage, eval, control,
                    |writer, row| writer.insert(storage, row, *on_conflict_do_nothing))
            }
            WriteOperation::Delete(input) => {
                let (_, mut rows) = batch.images(input, writer, storage, parameters, eval, control)?;
                writer.order_deletes(storage, &mut rows)?;
                let matched = rows.len() as u64;
                let mut deleted = 0;
                for row in rows {
                    control.check()?;
                    deleted += u64::from(writer.delete(storage, row.values())?);
                }
                Ok((matched, deleted))
            }
            WriteOperation::Update { rows, assignments, layout } => {
                let workspace = layout.workspace(0);
                let (offset, rows) = batch.images(rows, writer, storage, parameters, eval, control)?;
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
                    let expressions = workspace.row();
                    let mut after = before.clone();
                    for (assignment, &column) in assignments.iter().zip(&columns) {
                        let assignment_site = Some(AssignmentSite { column, row: (offset + index) as u64 + 1 });
                        let value = evaluate_assignment(writer, storage, assignment, Some(&before), parameters, EvalContext { assignment_site, ..eval }, &expressions)?;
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
}

/// Evaluate VALUES and defaults exactly once before choosing a conflict action.
pub fn execute_insert<W: StatementWriter>(
    rows: &[Vec<Assignment>],
    workspace: &physical_expr::ExpressionWorkspace,
    parameters: &[ScalarValue],
    writer: &mut W,
    storage: &W::Storage,
    eval: EvalContext<'_>,
    control: ExecContext<'_>,
    consume: impl FnMut(&mut W, &[ScalarValue]) -> Result<bool, W::Error>,
) -> Result<(u64, u64), W::Error> {
    insert_rows(rows, workspace, 0, parameters, None, writer, storage, eval, control, consume)
}

fn insert_rows<W: StatementWriter>(
    rows: &[Vec<Assignment>], workspace: &physical_expr::ExpressionWorkspace, offset: usize, parameters: &[ScalarValue],
    source: Option<&[Vec<ScalarValue>]>,
    writer: &mut W, storage: &W::Storage, eval: EvalContext<'_>, control: ExecContext<'_>,
    mut consume: impl FnMut(&mut W, &[ScalarValue]) -> Result<bool, W::Error>,
) -> Result<(u64, u64), W::Error> {
    let execution = control.execution();
    let eval = eval.with_control(&execution);
    let mut count = 0;
    let layout = W::layout(storage);
    let inputs = source.map_or(rows.len(), <[_]>::len);
    writer.prepare_insert(storage, inputs)?;
    // A source template overwrites exactly the same slots every time.
    // An ordinary VALUES list can assign different columns in each row.
    let mut reusable = source.map(|_| Row::nulls(layout));
    for input in 0..inputs {
        control.check()?;
        let (index, parameters) = match source {
            Some(batch) => (0, batch[input].as_slice()),
            None => (input, parameters),
        };
        let expressions = workspace.row();
        let mut fresh;
        let row = match &mut reusable {
            Some(row) => row,
            None => {
                fresh = Row::nulls(layout);
                &mut fresh
            }
        };
        for assignment in &rows[index] {
            let assignment_site = Some(AssignmentSite { column: W::column_id(storage, assignment.slot.0), row: (offset + index) as u64 + 1 });
            let value = evaluate_assignment(writer, storage, assignment, None, parameters, EvalContext { assignment_site, ..eval }, &expressions)?;
            row.set_with_layout(layout, assignment.slot.0, value).map_err(Error::from)?;
        }
        count += u64::from(consume(writer, row.values())?);
    }
    writer.finish_insert(inputs);
    Ok((count, count))
}

#[derive(Clone, Copy, Default)]
pub struct ImageStats {
    pub loops: u64,
    pub rows: u64,
    pub removed: u64,
}

pub fn read_images<W: StatementWriter>(
    input: &WriteRows,
    writer: &mut W,
    storage: &W::Storage,
    parameters: &[ScalarValue],
    eval: EvalContext<'_>,
    control: ExecContext<'_>,
) -> Result<Vec<Row>, W::Error> {
    let condition = input.condition.bind_constants(0, parameters, eval)?;
    let workspace = condition.workspace();
    // Release the cursor before applying changes to its source.
    let mut rows = Vec::new();
    let mut key = Vec::new();
    let bounds = match &input.point {
        Some(arguments) => crate::operator::access::point(arguments, parameters, &mut key)?,
        None => crate::operator::access::resolve(input.selection, parameters)?,
    };
    let Some(selection) = bounds else {
        return Ok(rows);
    };
    let mut accept = |row: W::Row<'_>| {
        control.check()?;
        let matched = condition.matches_with_input(
            |slot, declaration| Ok(row.value(slot.0, declaration)?),
            parameters, eval, &workspace,
        )?;
        if matched {
            rows.push(Row::materialize(W::layout(storage), &row).map_err(Error::from)?);
        }
        Ok(matched)
    };
    // The plain path has no per-row instrumentation.
    if writer.image_stats().is_some() {
        let sample = std::cell::Cell::new(ImageStats::default());
        writer.visit_images(storage, selection, Some(&sample), |row| {
            let matched = accept(row)?;
            let mut counts = sample.get();
            counts.rows += u64::from(matched);
            counts.removed += u64::from(!matched);
            sample.set(counts);
            Ok(())
        })?;
        if let Some(stats) = writer.image_stats() {
            let mut total = stats.get();
            total.loops += 1;
            total.rows += sample.get().rows;
            total.removed += sample.get().removed;
            stats.set(total);
        }
    } else {
        writer.visit(storage, selection, |row| accept(row).map(|_| ()))?;
    }
    Ok(rows)
}
