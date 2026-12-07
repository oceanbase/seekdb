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
    write::{Assignment, PhysicalWrite, WriteOperation, WriteRows},
    RowSelection,
};
use sql_logical_plan::{AssignmentValue, Expression, LogicalWrite};
use sql_types::SqlType;

use crate::{Lowering, ProgramError};

pub struct WriteColumn {
    pub id: u64,
    pub ty: SqlType,
    pub has_current_default: bool,
}

pub fn generate_write(
    write: LogicalWrite,
    columns: &[WriteColumn],
) -> Result<PhysicalWrite, ProgramError> {
    let ids = columns.iter().map(|column| column.id).collect::<Vec<_>>();
    let mut lowering = Lowering::new(&ids);
    let operation = match write {
        LogicalWrite::Insert(rows) => {
            let mut compiled = Vec::with_capacity(rows.len());
            for row in rows {
                let row = row
                    .into_iter()
                    .map(|assignment| lower(&mut lowering, columns, assignment))
                    .collect::<Result<Vec<_>, _>>()?;
                if columns.iter().enumerate().any(|(slot, column)| {
                    column.has_current_default
                        && !row.iter().any(|assignment| assignment.slot == slot)
                }) {
                    return Err(ProgramError::Unsupported);
                }
                compiled.push(row);
            }
            WriteOperation::Insert(compiled)
        }
        LogicalWrite::Update {
            filter,
            assignments,
        } => {
            let rows = select_rows(&mut lowering, &filter, ids.first().copied())?;
            let mut seen = std::collections::HashSet::new();
            let mut updates = Vec::with_capacity(assignments.len());
            for assignment in assignments {
                let assignment = lower(&mut lowering, columns, assignment)?;
                if !seen.insert(assignment.slot) {
                    return Err(ProgramError::Unsupported);
                }
                updates.push(assignment);
            }
            WriteOperation::Update {
                rows,
                assignments: updates,
            }
        }
        LogicalWrite::Delete { filter } => {
            WriteOperation::Delete(select_rows(&mut lowering, &filter, ids.first().copied())?)
        }
    };
    Ok(PhysicalWrite {
        program: lowering.finish()?,
        operation,
    })
}

fn select_rows(
    lowering: &mut Lowering<'_>,
    filter: &[sql_logical_plan::Predicate],
    primary_key: Option<u64>,
) -> Result<WriteRows, ProgramError> {
    let selection = sql_optimizer::primary_key_lookup(filter, primary_key)
        .map_or(RowSelection::Full, RowSelection::PrimaryKey);
    let condition = filter
        .iter()
        .map(|test| lowering.predicate(test))
        .collect::<Result<_, _>>()?;
    Ok(WriteRows {
        selection,
        condition,
    })
}

fn lower(
    lowering: &mut Lowering<'_>,
    columns: &[WriteColumn],
    assignment: sql_logical_plan::Assignment,
) -> Result<Assignment, ProgramError> {
    let slot = columns
        .iter()
        .position(|column| column.id == assignment.column)
        .ok_or(ProgramError::Unsupported)?;
    let column = &columns[slot];
    let expression = match assignment.value {
        AssignmentValue::Default if column.has_current_default => {
            return Err(ProgramError::Unsupported)
        }
        AssignmentValue::Default => Expression::Null,
        AssignmentValue::Scalar(expr) => expr,
    };
    let value = lowering.assignment(&expression, column.ty)?;
    Ok(Assignment { slot, value })
}
