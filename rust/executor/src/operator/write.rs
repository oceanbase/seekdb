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
use crate::operator::{ExecContext, MemoryLimit, ReadInterruption, ScanBounds};
use values::{Row, RowAccess, ScalarValue};
use sql_types::RowLayout;
use physical_expr::{AssignmentSite, Error, EvalContext, ExpressionWorkspace};

/// A heap supplies decoded rows. A view query can lend its selected
/// batch until the qualifying before-images have been retained.
pub enum WriteInput<'a> {
    Stored(Row),
    Batch(&'a column_batch::DataChunk, &'a RowLayout),
}

/// Writes through a statement-owned snapshot and savepoint.
pub trait StatementWriter {
    type Storage;
    /// Bound sparse updates before expanding an array to fill missing slots.
    const MAX_ROW_BYTES: usize;
    type Error: From<Error> + From<ReadInterruption> + From<super::MemoryLimit>;

    fn layout(storage: &Self::Storage) -> &RowLayout;
    fn column_id(storage: &Self::Storage, slot: usize) -> u64;

    fn next_value(&self, storage: &Self::Storage, slot: usize) -> Result<ScalarValue, Self::Error>;

    fn visit_images(
        &mut self,
        storage: &Self::Storage,
        selection: ScanBounds,
        sample: Option<&std::cell::Cell<ImageStats>>,
        consume: impl FnMut(WriteInput<'_>) -> Result<(), Self::Error>,
    ) -> Result<(), Self::Error>;

    /// The entire input batch reached the consumer, including rows
    /// suppressed by BEFORE triggers or conflict handling.
    fn finish_insert(&mut self, _inputs: usize) {}

    fn image_budget(&self) -> Option<&crate::MemoryBudget> { None }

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
    workspace: &ExpressionWorkspace,
) -> Result<ScalarValue, W::Error> {
    let evaluate = |expr: &physical_expr::PhysicalExpr| {
        let (slot, value) = workspace.values(before.map_or(&[], Row::values), parameters, context)?
            .output(expr)?;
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
    Image(usize, &'a Row),
}

impl WriteBatch<'_> {
    fn images<W: StatementWriter>(
        self, input: &WriteRows, writer: &mut W, storage: &W::Storage,
        parameters: &[ScalarValue], eval: EvalContext<'_>, control: ExecContext<'_>,
    ) -> Result<(usize, Vec<Row>, Option<crate::Reservation>), W::Error> {
        match self {
            Self::All => {
                let (rows, retained) = read_images(input, writer, storage, parameters, eval, control)?;
                Ok((0, rows, retained))
            }
            Self::Image(index, image) => Ok((index, vec![image.clone()], None)),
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
                let (offset, rows) = match batch {
                    WriteBatch::All => (0, rows.as_slice()),
                    WriteBatch::Values(index) => (index, std::slice::from_ref(rows.get(index).ok_or(Error::InvalidProgram)?)),
                    _ => return Err(Error::InvalidProgram.into()),
                };
                insert_rows(rows, &layout.workspace(0), offset, parameters, writer, storage, eval, control,
                    |writer, row| writer.insert(storage, row, *on_conflict_do_nothing))
            }
            WriteOperation::Delete(input) => {
                let (_, mut rows, mut retained) = batch.images(input, writer, storage, parameters, eval, control)?;
                writer.order_deletes(storage, &mut rows)?;
                let matched = rows.len() as u64;
                let mut deleted = 0;
                for row in rows {
                    control.check()?;
                    deleted += u64::from(writer.delete(storage, row.values())?);
                    if let Some(held) = &mut retained { held.release_row(&row.into_values()); }
                }
                Ok((matched, deleted))
            }
            WriteOperation::Update { rows, assignments, layout } => {
                let workspace = layout.workspace(0);
                let (offset, rows, mut retained) = batch.images(rows, writer, storage, parameters, eval, control)?;
                let mut matched = 0;
                let columns = assignments
                    .iter()
                    .map(|assignment| W::column_id(storage, assignment.slot.0))
                    .collect::<Vec<_>>();
                let layout = W::layout(storage);
                let mut changed = 0;
                for (index, before) in rows.into_iter().enumerate() {
                    control.check()?;
                    if !before_update(writer, &before)? {
                        if let Some(held) = &mut retained { held.release_row(&before.into_values()); }
                        continue;
                    }
                    let mut after = before.clone();
                    for (assignment, &column) in assignments.iter().zip(&columns) {
                        let assignment_site = Some(AssignmentSite { column, row: (offset + index) as u64 + 1 });
                        let value = evaluate_assignment(writer, storage, assignment, Some(&before), parameters, EvalContext { assignment_site, ..eval }, &workspace)?;
                        after.set_with_layout(layout, assignment.slot.0, value).map_err(Error::from)?;
                    }
                    if writer.update(storage, before.values(), after.values(), &columns)? {
                        matched += 1;
                        changed += u64::from(before != after);
                    }
                    if let Some(held) = &mut retained { held.release_row(&before.into_values()); }
                }
                Ok((matched, changed))
            }
        }
    }
}

/// Evaluate VALUES and defaults exactly once before choosing a conflict action.
pub fn execute_insert<W: StatementWriter>(
    rows: &[Vec<Assignment>],
    workspace: &ExpressionWorkspace,
    parameters: &[ScalarValue],
    writer: &mut W,
    storage: &W::Storage,
    eval: EvalContext<'_>,
    control: ExecContext<'_>,
    consume: impl FnMut(&mut W, &[ScalarValue]) -> Result<bool, W::Error>,
) -> Result<(u64, u64), W::Error> {
    insert_rows(rows, workspace, 0, parameters, writer, storage, eval, control, consume)
}

fn insert_rows<W: StatementWriter>(
    rows: &[Vec<Assignment>], workspace: &ExpressionWorkspace, offset: usize, parameters: &[ScalarValue],
    writer: &mut W, storage: &W::Storage, eval: EvalContext<'_>, control: ExecContext<'_>,
    mut consume: impl FnMut(&mut W, &[ScalarValue]) -> Result<bool, W::Error>,
) -> Result<(u64, u64), W::Error> {
    let execution = control.execution();
    let eval = eval.with_control(&execution);
    let mut count = 0;
    let layout = W::layout(storage);
    writer.prepare_insert(storage, rows.len())?;
    for (index, assignments) in rows.iter().enumerate() {
        control.check()?;
        let mut row = Row::nulls(layout);
        for assignment in assignments {
            let assignment_site = Some(AssignmentSite { column: W::column_id(storage, assignment.slot.0), row: (offset + index) as u64 + 1 });
            let value = evaluate_assignment(writer, storage, assignment, None, parameters, EvalContext { assignment_site, ..eval }, workspace)?;
            row.set_with_layout(layout, assignment.slot.0, value).map_err(Error::from)?;
        }
        count += u64::from(consume(writer, row.values())?);
    }
    writer.finish_insert(rows.len());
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
) -> Result<(Vec<Row>, Option<crate::Reservation>), W::Error> {
    let mut retained = writer.image_budget().map(|budget| budget.for_execution(control).reserve());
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
        return Ok((rows, retained));
    };
    let sample = writer.image_stats().map(|_| std::cell::Cell::new(ImageStats::default()));
    writer.visit_images(storage, selection, sample.as_ref(), |input| {
        control.check()?;
        let before = rows.len();
        let read = match input {
            WriteInput::Stored(row) => {
                if workspace
                    .borrowed(&|slot, declaration| Ok(row.owned_value(slot.0, declaration)?), parameters, eval)?
                    .matches(&condition, |_| {})?
                {
                    let row = Row::materialize(W::layout(storage), row).map_err(Error::from)?;
                    if let Some(held) = &mut retained {
                        held.reserve_slot(&mut rows)?;
                        let values = row.into_values();
                        held.retain_row(&values)?;
                        rows.push(Row::from_values(values));
                    } else {
                        rows.push(row);
                    }
                }
                1
            }
            WriteInput::Batch(chunk, layout) => {
                let retained = retained.as_mut().ok_or(Error::InvalidProgram)?;
                // A volatile predicate may change a sequence. Check the
                // entire delivery fits before its first observable effect.
                // Only matched images continue to count on the next pull.
                let materializer = chunk.materializer(layout).map_err(Error::from)?;
                if condition.iter().any(|expr| !expr.independent()) {
                    let count = chunk.logical_len();
                    if rows.capacity() - rows.len() < count {
                        let before = rows.capacity();
                        let extra = count - (before - rows.len());
                        retained.grow(extra * size_of::<Row>())?;
                        rows.try_reserve_exact(count).map_err(|_| MemoryLimit)?;
                        retained.grow((rows.capacity() - before - extra) * size_of::<Row>())?;
                    }
                    let start = retained.bytes();
                    for position in chunk.rows().iter(chunk.physical_len()) {
                        let row = materializer.retain(position).map_err(Error::from)?;
                        retained.retain_row(&row)?;
                    }
                    retained.resize(start)?;
                }
                let selected = workspace.batch(chunk, parameters, eval, eval.column_cache())?
                    .select(&condition, |_, _| {})?;
                for position in selected.iter(chunk.physical_len()) {
                    let values = materializer.retain(position).map_err(Error::from)?;
                    retained.reserve_slot(&mut rows)?;
                    retained.retain_row(&values)?;
                    rows.push(Row::new(W::layout(storage), values).map_err(Error::from)?);
                }
                chunk.logical_len()
            }
        };
        if let Some(sample) = &sample {
            let matched = rows.len() - before;
            let mut counts = sample.get();
            counts.rows += matched as u64;
            counts.removed += (read - matched) as u64;
            sample.set(counts);
        }
        Ok(())
    })?;
    if let (Some(stats), Some(sample)) = (writer.image_stats(), sample) {
        let mut total = stats.get();
        total.loops += 1;
        total.rows += sample.get().rows;
        total.removed += sample.get().removed;
        stats.set(total);
    }
    Ok((rows, retained))
}
