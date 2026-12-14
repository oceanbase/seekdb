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

use executor::plan::{
    write::{Assignment, WriteOperation, WriteRows},
    PrimaryKeySelection,
};
use binding::bound::{AssignmentValue, BoundWrite};
use scalar::{PhysicalExpr, TypedValue};
use std::sync::Arc;
use sql_types::LogicalType;

use super::{Lowering, LoweringError};

pub struct WriteColumn {
    pub id: u64,
    pub logical_type: LogicalType,
    pub default: ColumnDefault,
}

pub enum ColumnDefault {
    Absent,
    Constant(TypedValue),
    Unsupported,
}

pub struct LoweredWrite {
    pub parameter_types: std::collections::BTreeMap<usize, sql_types::LogicalType>,
    pub operation: WriteOperation,
}

pub fn generate_write(
    write: BoundWrite,
    columns: &[WriteColumn],
    selection: PrimaryKeySelection,
) -> Result<LoweredWrite, LoweringError> {
    let ids = columns.iter().map(|column| column.id).collect::<Vec<_>>();
    let mut lowering = Lowering::new(&ids);
    let operation = match write {
        BoundWrite::Insert(rows) => {
            let mut compiled = Vec::with_capacity(rows.len());
            for row in rows {
                let mut row = row
                    .into_iter()
                    .map(|assignment| lower(&mut lowering, columns, assignment))
                    .collect::<Result<Vec<_>, _>>()?;
                for (slot, column) in columns.iter().enumerate() {
                    if !matches!(column.default, ColumnDefault::Absent)
                        && !row.iter().any(|assignment| assignment.slot.0 == slot)
                    {
                        row.push(Assignment { slot: scalar::InputSlot(slot), value: lower_default(&mut lowering, column)? });
                    }
                }
                compiled.push(row);
            }
            WriteOperation::Insert(compiled)
        }
        BoundWrite::Update {
            filter,
            assignments,
        } => {
            let rows = select_rows(&mut lowering, &filter, selection)?;
            let mut seen = std::collections::HashSet::new();
            let mut updates = Vec::with_capacity(assignments.len());
            for assignment in assignments {
                let assignment = lower(&mut lowering, columns, assignment)?;
                if !seen.insert(assignment.slot.0) {
                    return Err(LoweringError::Unsupported);
                }
                updates.push(assignment);
            }
            WriteOperation::Update {
                rows,
                assignments: updates,
            }
        }
        BoundWrite::Delete { filter } => {
            WriteOperation::Delete(select_rows(&mut lowering, &filter, selection)?)
        }
    };
    Ok(LoweredWrite {
        parameter_types: lowering.parameter_types(),
        operation,
    })
}

fn select_rows(
    lowering: &mut Lowering<'_>,
    filter: &[binding::bound::BoundPredicate],
    selection: PrimaryKeySelection,
) -> Result<WriteRows, LoweringError> {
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
    assignment: binding::bound::Assignment,
) -> Result<Assignment, LoweringError> {
    let slot = columns
        .iter()
        .position(|column| binding::bound::CatalogColumnId(column.id) == assignment.column)
        .ok_or(LoweringError::Unsupported)?;
    let column = &columns[slot];
    let value = match assignment.value {
        AssignmentValue::Default => lower_default(lowering, column)?,
        AssignmentValue::Scalar(expr) => lowering.assignment(&expr, assignment.target_type)?,
    };
    Ok(Assignment { slot: scalar::InputSlot(slot), value })
}

fn lower_default(
    lowering: &mut Lowering<'_>,
    column: &WriteColumn,
) -> Result<Arc<PhysicalExpr>, LoweringError> {
    let value = match &column.default {
        ColumnDefault::Absent => TypedValue::NULL,
        ColumnDefault::Constant(value) => value.clone(),
        ColumnDefault::Unsupported => return Err(LoweringError::Unsupported),
    };
    lowering.constant_assignment(value, column.logical_type.clone())
}
