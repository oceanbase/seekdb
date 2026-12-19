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

use crate::plan::write::{Assignment, WriteOperator, WriteRows, WriteValue};
use crate::{ExecContext, ReadInterruption, ScanBounds};
use scalar::{AssignmentSite, Error, EvalContext, ExpressionRow};
use sql_types::RowLayout;
use values::{Row, RowAccess, ScalarValue};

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

// INSERT has no input tuple, so a subscripted target starts at NULL even
// if the column has a default. UPDATE evaluates every expression on the old row.
fn evaluate_assignment<W: StatementWriter>(
    writer: &W,
    storage: &W::Storage,
    assignment: &Assignment,
    before: Option<&Row>,
    parameters: &[ScalarValue],
    context: EvalContext<'_>,
    expressions: &ExpressionRow<'_>,
) -> Result<ScalarValue, W::Error> {
    let evaluate = |expr: &scalar::PhysicalExpr, expected| {
        let (column, value) = expressions.evaluate_output(
            expr,
            |slot, declaration| Ok(before.ok_or(Error::MissingInput)?.value(slot.0, declaration)?),
            parameters,
            context,
        )?;
        if column != expected {
            return Err(Error::InvalidProgram);
        }
        Ok(value)
    };
    match &assignment.value {
        WriteValue::NextValue => writer.next_value(storage, assignment.slot.0),
        WriteValue::Expression(value) => Ok(evaluate(value, assignment.slot.0)?),
        WriteValue::ArrayElements { ty, changes } => {
            let base = match before {
                Some(row) => row.values().get(assignment.slot.0).ok_or(Error::InvalidProgram)?,
                None => &ScalarValue::NULL,
            };
            let edits = changes
                .iter()
                .map(|[key, value]| Ok((evaluate(key, 0)?, evaluate(value, 1)?)));
            Ok(scalar::assign_array(base, *ty, W::MAX_ROW_BYTES, edits)?)
        }
    }
}

/// A statement attempt owns its writer and counts. Consuming this state
/// prevents replaying a write through the read-side rescan protocol.
pub struct WriteState<'a, W: StatementWriter> {
    pub operation: &'a WriteOperator,
    pub writer: &'a mut W,
    pub storage: &'a W::Storage,
    pub eval: EvalContext<'a>,
    pub control: ExecContext<'a>,
}

pub struct WriteCounts {
    pub matched: u64,
    pub changed: u64,
}

impl<W: StatementWriter> WriteState<'_, W> {
    pub fn execute(self, parameters: &[ScalarValue]) -> Result<WriteCounts, W::Error> {
        self.run(parameters, None)
    }

    pub fn insert_select(self, input: crate::QueryBatches<'_, W::Error>) -> Result<WriteCounts, W::Error> {
        self.run(&[], Some(input))
    }

    fn run(
        self,
        parameters: &[ScalarValue],
        input: Option<crate::QueryBatches<'_, W::Error>>,
    ) -> Result<WriteCounts, W::Error> {
        let Self {
            operation,
            writer,
            storage,
            eval,
            control,
        } = self;
        if input.is_some() && !matches!(operation, WriteOperator::Insert { .. }) {
            return Err(Error::InvalidProgram.into());
        }
        control.check()?;
        let execution = control.execution();
        let eval = eval.with_control(&execution);
        match operation {
            WriteOperator::Insert { rows, layout } => {
                let workspace = layout.workspace(0);
                let layout = W::layout(storage);
                let mut count = 0;
                let mut insert =
                    |assignments: &[Assignment], parameters: &[ScalarValue]| -> Result<(), W::Error> {
                        control.check()?;
                        let expressions = workspace.row();
                        let mut row = Row::nulls(layout);
                        for assignment in assignments {
                            let assignment_site = Some(AssignmentSite {
                                column: W::column_id(storage, assignment.slot.0),
                                row: count + 1,
                            });
                            let value = evaluate_assignment(
                                writer,
                                storage,
                                assignment,
                                None,
                                parameters,
                                EvalContext {
                                    assignment_site,
                                    ..eval
                                },
                                &expressions,
                            )?;
                            row.set_with_layout(layout, assignment.slot.0, value)
                                .map_err(Error::from)?;
                        }
                        writer.insert(storage, row.values())?;
                        count += 1;
                        Ok(())
                    };
                if let Some(mut input) = input {
                    // The target is bound to the SELECT output as a single typed row.
                    let [assignments] = rows.as_slice() else {
                        return Err(Error::InvalidProgram.into());
                    };
                    let mut batch = crate::RowBatch::new(std::num::NonZeroUsize::new(64).unwrap());
                    while input.read_into(&mut batch)? {
                        for row in batch.rows() {
                            insert(assignments, row)?;
                        }
                    }
                } else {
                    for assignments in rows {
                        insert(assignments, parameters)?;
                    }
                }
                Ok(WriteCounts {
                    matched: count,
                    changed: count,
                })
            }
            WriteOperator::Delete(input) => {
                let rows = read_images(input, writer, storage, parameters, eval, control)?;
                let matched = rows.len() as u64;
                let mut deleted = 0;
                for row in rows {
                    control.check()?;
                    deleted += u64::from(writer.delete(storage, row.values())?);
                }
                Ok(WriteCounts {
                    matched,
                    changed: deleted,
                })
            }
            WriteOperator::Update {
                rows,
                assignments,
                layout,
            } => {
                let workspace = layout.workspace(0);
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
                    let expressions = workspace.row();
                    let mut after = before.clone();
                    for (assignment, &column) in assignments.iter().zip(&columns) {
                        let assignment_site = Some(AssignmentSite {
                            column,
                            row: index as u64 + 1,
                        });
                        let value = evaluate_assignment(
                            writer,
                            storage,
                            assignment,
                            Some(&before),
                            parameters,
                            EvalContext {
                                assignment_site,
                                ..eval
                            },
                            &expressions,
                        )?;
                        after
                            .set_with_layout(layout, assignment.slot.0, value)
                            .map_err(Error::from)?;
                    }
                    let (before, after) = (before.values(), after.values());
                    changed += u64::from(before != after);
                    writer.update(storage, before, after, &columns)?;
                }
                Ok(WriteCounts { matched, changed })
            }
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
    let workspace = input.condition.workspace();
    writer.visit(storage, selection, |row| {
        control.check()?;
        if input.condition.matches_with_input(
            |slot, declaration| Ok(row.value(slot.0, declaration)?),
            parameters,
            eval,
            &workspace,
        )? {
            rows.push(Row::materialize(W::layout(storage), &row).map_err(Error::from)?);
        }
        Ok(())
    })?;
    Ok(rows)
}
