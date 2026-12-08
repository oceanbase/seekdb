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
use logical_plan::{AssignmentValue, LogicalWrite};
use scalar::Value;
use sql_types::SqlType;

use crate::{Lowering, ProgramError};

pub struct WriteColumn {
    pub id: u64,
    pub ty: SqlType,
    pub default: ColumnDefault,
}

pub enum ColumnDefault {
    Absent,
    Constant(Value),
    Unsupported,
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
                let mut row = row
                    .into_iter()
                    .map(|assignment| lower(&mut lowering, columns, assignment))
                    .collect::<Result<Vec<_>, _>>()?;
                for (slot, column) in columns.iter().enumerate() {
                    if !matches!(column.default, ColumnDefault::Absent)
                        && !row.iter().any(|assignment| assignment.slot == slot)
                    {
                        row.push(Assignment { slot, value: lower_default(&mut lowering, column)? });
                    }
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
    filter: &[logical_plan::Predicate],
    primary_key: Option<u64>,
) -> Result<WriteRows, ProgramError> {
    let selection = optimizer::primary_key_lookup(filter, primary_key)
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
    assignment: logical_plan::Assignment,
) -> Result<Assignment, ProgramError> {
    let slot = columns
        .iter()
        .position(|column| column.id == assignment.column)
        .ok_or(ProgramError::Unsupported)?;
    let column = &columns[slot];
    let value = match assignment.value {
        AssignmentValue::Default => lower_default(lowering, column)?,
        AssignmentValue::Scalar(expr) => lowering.assignment(&expr, column.ty)?,
    };
    Ok(Assignment { slot, value })
}

fn lower_default(
    lowering: &mut Lowering<'_>,
    column: &WriteColumn,
) -> Result<scalar::NodeId, ProgramError> {
    let value = match &column.default {
        ColumnDefault::Absent => Value::Null,
        ColumnDefault::Constant(value) => value.clone(),
        ColumnDefault::Unsupported => return Err(ProgramError::Unsupported),
    };
    lowering.constant_assignment(value, column.ty)
}
