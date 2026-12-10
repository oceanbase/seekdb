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

use physical_plan::write::{Assignment, DuplicateAction};
use physical_plan::{
    FulltextOutput, FulltextSearch, PrimaryKeySelection,
    write::{WriteAccess, WriteOperation, WriteRows},
};
use crate::{ExecContext, FulltextSource, MemoryLimit, ReadInterruption, ScanBounds};
use crate::memory::MemoryBudget;
use crate::retrieval::FulltextScan;
use row_data::{OwnedRow, Row, RowLayout, Truth, Value, ValueRef};
use scalar::{AssignmentSite, Error, EvalContext};

/// Writes through a statement-owned snapshot and savepoint.
pub trait StatementWriter {
    type Storage;
    type Row<'row>: Row;
    type Error: From<Error> + From<ReadInterruption> + From<MemoryLimit>;

    fn layout(storage: &Self::Storage) -> &RowLayout;
    fn column_id(storage: &Self::Storage, slot: usize) -> u64;
    /// Return the physical key of a stored row on this table.
    fn row_key(storage: &Self::Storage, row: &[Value]) -> Result<Vec<u8>, Self::Error>;

    fn fulltext<'a>(
        &'a self, storage: &'a Self::Storage, search: &FulltextSearch,
        query: ValueRef<'_>, control: ExecContext<'a>,
        reserve: &mut impl FnMut(usize) -> Result<(), MemoryLimit>,
    ) -> Result<impl FulltextSource<Error = Self::Error> + 'a, Self::Error>;

    fn visit(
        &self,
        storage: &Self::Storage,
        selection: ScanBounds,
        consume: impl FnMut(Self::Row<'_>) -> Result<(), Self::Error>,
    ) -> Result<(), Self::Error>;

    /// Reserve an existing row and validate its write version without staging a mutation.
    fn lock_row(&self, storage: &Self::Storage, row: &[Value]) -> Result<(), Self::Error>;

    fn conflicting_rows<'row>(
        &self, storage: &'row Self::Storage, row: &[Value],
    ) -> Result<Vec<OwnedRow<'row>>, Self::Error>;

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

pub fn insert_projected_row<W: StatementWriter>(
    writer: &mut W, storage: &W::Storage, assignments: &[Assignment],
    duplicate: &DuplicateAction, input: &[Value], parameters: &[Value], eval: EvalContext<'_>, row_number: u64,
) -> Result<u64, W::Error> {
    let row = project_insert::<W>(storage, assignments, input, parameters, eval, row_number)?;
    apply_insert(writer, storage, row.values(), duplicate, parameters, eval, row_number)
}

fn project_insert<'a, W: StatementWriter>(
    storage: &'a W::Storage, assignments: &[Assignment], input: &[Value],
    parameters: &[Value], eval: EvalContext<'_>, row_number: u64,
) -> Result<OwnedRow<'a>, W::Error> {
    let mut row = OwnedRow::nulls(W::layout(storage));
    for assignment in assignments {
        let assignment_site = Some(AssignmentSite {
            column: W::column_id(storage, assignment.slot.0),
            row: row_number,
        });
        let value = assignment.value.evaluate_with_values(input, parameters, EvalContext { assignment_site, ..eval })?;
        row.set(assignment.slot.0, value).map_err(Error::from)?;
    }
    Ok(row)
}

fn apply_insert<W: StatementWriter>(
    writer: &mut W, storage: &W::Storage, row: &[Value], duplicate: &DuplicateAction,
    parameters: &[Value], eval: EvalContext<'_>, row_number: u64,
) -> Result<u64, W::Error> {
    if matches!(duplicate, DuplicateAction::Error) {
        writer.insert(storage, row)?;
        return Ok(1);
    }
    let conflicts = writer.conflicting_rows(storage, row)?;
    match duplicate {
        DuplicateAction::Replace => {
            for old in &conflicts {
                writer.delete(storage, old.values())?;
            }
        }
        DuplicateAction::Update(assignments) => {
            if let Some(old) = conflicts.first() {
                let width = old.values().len();
                let mut inputs = old.values().to_vec();
                inputs.try_reserve_exact(row.len()).map_err(|_| MemoryLimit)?;
                inputs.extend_from_slice(row);
                let mut columns = Vec::with_capacity(assignments.len());
                for assignment in assignments {
                    let slot = assignment.slot.0;
                    let column = W::column_id(storage, slot);
                    let assignment_site = Some(AssignmentSite { column, row: row_number });
                    let value = assignment.value.evaluate_with_values(&inputs, parameters, EvalContext {
                        assignment_site, ..eval
                    })?;
                    inputs[slot] = value;
                    columns.push(column);
                }
                inputs.truncate(width);
                let updated = OwnedRow::new(W::layout(storage), inputs).map_err(Error::from)?;
                if old.values() == updated.values() {
                    writer.lock_row(storage, old.values())?;
                    return Ok(0);
                }
                writer.update(storage, old.values(), updated.values(), &columns)?;
                return Ok(2);
            }
        }
        DuplicateAction::Error => unreachable!(),
    }
    writer.insert(storage, row)?;
    Ok(conflicts.len() as u64 + 1)
}

pub fn execute_write<W: StatementWriter>(
    operation: &WriteOperation,
    parameters: &[Value],
    writer: &mut W,
    storage: &W::Storage,
    eval: EvalContext<'_>,
    control: ExecContext<'_>,
) -> Result<(u64, u64), W::Error> {
    control.check()?;
    let eval = EvalContext { control: control.execution(), ..eval };
    match operation {
        WriteOperation::Insert { rows, duplicate } => {
            let mut changed = 0u64;
            for (index, assignments) in rows.iter().enumerate() {
                control.check()?;
                let number = index as u64 + 1;
                let affected = insert_projected_row(writer, storage, assignments, duplicate, &[], parameters, eval, number)?;
                changed = changed.checked_add(affected).ok_or(MemoryLimit)?;
            }
            Ok((rows.len() as u64, changed))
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
                for (assignment, &column) in assignments.iter().zip(&columns) {
                    let assignment_site = Some(AssignmentSite { column, row: index as u64 + 1 });
                    let value = assignment.value.evaluate_row_with_parameters(&after, parameters, EvalContext { assignment_site, ..eval })?;
                    after.set(assignment.slot.0, value).map_err(Error::from)?;
                }
                let (before, after) = (before.values(), after.values());
                changed += u64::from(before != after);
                writer.update(storage, before, after, &columns)?;
            }
            Ok((matched, changed))
        }
    }
}

fn read_images<'a, W: StatementWriter>(
    input: &WriteRows,
    writer: &mut W,
    storage: &'a W::Storage,
    parameters: &[Value],
    eval: EvalContext<'_>,
    control: ExecContext<'_>,
) -> Result<Vec<OwnedRow<'a>>, W::Error> {
    // Release the cursor before applying changes to its source.
    let mut rows = Vec::new();
    let layout = W::layout(storage);
    if let WriteAccess::Primary(selection) = &input.access {
        if input.lookups.is_empty() {
            if let Some(selection) = crate::access::resolve(*selection, parameters)? {
                writer.visit(storage, selection, |row| {
                    control.check()?;
                    if scalar::matches_filter(&input.condition, &row, parameters, eval)? {
                        rows.push(OwnedRow::materialize(layout, &row).map_err(Error::from)?);
                    }
                    Ok(())
                })?;
            }
            return Ok(rows);
        }
    }

    let memory = MemoryBudget::new(control.memory_budget_bytes(), control.spill_limit());
    let mut query_memory = memory.reserve();
    let mut lookups = Vec::new();
    lookups.try_reserve_exact(input.lookups.len()).map_err(|_| MemoryLimit)?;
    let mut added_columns = 0;
    for search in &input.lookups {
        let query = search.search.evaluate_without_row(parameters, eval)?;
        let source = writer.fulltext(storage, search, query.as_ref(), control, &mut |bytes| {
            query_memory.grow(bytes)
        })?;
        let phrase = search.has_phrase_filter();
        added_columns += 1 + usize::from(phrase);
        let lookup = FulltextScan::new(source, FulltextOutput::Scores, control, &mut query_memory)?;
        lookups.push((phrase, lookup));
    }
    let mut consume = |mut values: Vec<Value>| -> Result<(), W::Error> {
        control.check()?;
        values.try_reserve_exact(added_columns).map_err(|_| MemoryLimit)?;
        for (phrase, lookup) in &mut lookups {
            lookup.append_score(&mut values, 0, *phrase)?;
        }
        for condition in &input.condition {
            if condition.evaluate_with_values(&values, parameters, eval)?.truth().map_err(Error::from)? != Truth::True {
                return Ok(());
            }
        }
        values.truncate(layout.len());
        rows.push(OwnedRow::new(layout, values).map_err(Error::from)?);
        Ok(())
    };
    match &input.access {
        WriteAccess::Primary(selection) => {
            if let Some(selection) = crate::access::resolve(*selection, parameters)? {
                writer.visit(storage, selection, |row| {
                    consume(OwnedRow::materialize(layout, &row).map_err(Error::from)?.into_values())
                })?;
            }
        }
        WriteAccess::PrimaryMatch { key, search } => {
            if let Some(bounds) = crate::access::resolve(PrimaryKeySelection::Point(*key), parameters)? {
                let query = search.search.evaluate_without_row(parameters, eval)?;
                let mut source = writer.fulltext(storage, search, query.as_ref(), control, &mut |bytes| {
                    query_memory.grow(bytes)
                })?;
                writer.visit(storage, bounds, |row| {
                    control.check()?;
                    let row = OwnedRow::materialize(layout, &row).map_err(Error::from)?;
                    if source.matches_document(row.values(), search.has_phrase_filter())? {
                        consume(row.into_values())?;
                    }
                    Ok(())
                })?;
            }
        }
        WriteAccess::Fulltext(search) => {
            let query = search.search.evaluate_without_row(parameters, eval)?;
            let source = writer.fulltext(storage, search, query.as_ref(), control, &mut |bytes| {
                query_memory.grow(bytes)
            })?;
            let mut scan = FulltextScan::new(source, search.output, control, &mut query_memory)?;
            while let Some(row) = scan.next()? {
                consume(row)?;
            }
        }
    }
    Ok(rows)
}
