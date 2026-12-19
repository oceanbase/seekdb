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
    write::{Assignment, WriteOperator, WriteRows, WriteValue},
    PrimaryKeySelection,
};
use query::{AssignmentValue, BoundWrite};
use scalar::{ExpressionGroup, PhysicalExpr, ScalarValue, WorkspaceLayout};
use std::sync::Arc;
use sql_types::SqlType;

use super::{Lowering, LoweringError};

pub struct WriteColumn {
    pub primary: bool,
    pub id: u64,
    pub sql_type: SqlType,
    pub default: ColumnDefault,
}

pub enum ColumnDefault {
    Absent,
    Identity { always: bool },
    Constant(ScalarValue),
    Expression {
        value: Arc<query::Expr>,
        program: std::sync::OnceLock<(Arc<PhysicalExpr>, WorkspaceLayout)>,
    },
    Unsupported,
}

pub struct LoweredWrite {
    pub parameter_types: std::collections::BTreeMap<usize, SqlType>,
    pub operation: WriteOperator,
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
            let mut layout = WorkspaceLayout::default();
            let mut compiled = Vec::with_capacity(rows.len());
            for row in rows {
                let mut row_layout = WorkspaceLayout::default();
                let mut row = row
                    .into_iter()
                    .map(|assignment| lower(&mut lowering, columns, assignment, &mut row_layout))
                    .collect::<Result<Vec<_>, _>>()?;
                for (slot, column) in columns.iter().enumerate() {
                    if !matches!(column.default, ColumnDefault::Absent)
                        && !row.iter().any(|assignment| assignment.slot.0 == slot)
                    {
                        row.push(Assignment {
                            slot: scalar::InputSlot(slot),
                            value: lower_default(&mut lowering, column, slot, &mut row_layout)?,
                        });
                    }
                }
                layout.include(&row_layout);
                compiled.push(row);
            }
            WriteOperator::Insert { rows: compiled, layout }
        }
        BoundWrite::Update {
            filter,
            assignments,
        } => {
            let rows = select_rows(&mut lowering, &filter, selection)?;
            let mut layout = WorkspaceLayout::default();
            let updates = assignments
                .into_iter()
                .map(|assignment| lower(&mut lowering, columns, assignment, &mut layout))
                .collect::<Result<Vec<_>, _>>()?;
            WriteOperator::Update {
                rows,
                assignments: updates,
                layout,
            }
        }
        BoundWrite::Delete { filter } => {
            WriteOperator::Delete(select_rows(&mut lowering, &filter, selection)?)
        }
    };
    Ok(LoweredWrite {
        parameter_types: lowering.parameter_types(),
        operation,
    })
}

fn select_rows(
    lowering: &mut Lowering<'_>,
    filter: &[query::Predicate],
    selection: PrimaryKeySelection,
) -> Result<WriteRows, LoweringError> {
    let condition = filter
        .iter()
        .map(|test| lowering.predicate(test))
        .collect::<Result<_, _>>()?;
    Ok(WriteRows {
        selection,
        condition: ExpressionGroup::predicates(condition),
    })
}

impl WriteColumn {
    fn assignment(
        &self,
        lowering: &mut Lowering<'_>,
        value: &query::Expr,
        target: SqlType,
    ) -> Result<std::sync::Arc<scalar::PhysicalExpr>, LoweringError> {
        // The binder already coerced the value to numeric. An unconstrained
        // numeric has no fixed scale, even though its physical slot has limits.
        if Some(&self.sql_type).is_some_and(|ty| {
            let ty = ty.base_type();
            ty.builtin() == Some(sql_types::postgres::Oid::NUMERIC) && ty.typmod() == -1
        }) {
            lowering.expression(value)
        } else {
            lowering.assignment(value, target)
        }
    }
}

fn lower(
    lowering: &mut Lowering<'_>,
    columns: &[WriteColumn],
    assignment: query::Assignment,
    layout: &mut WorkspaceLayout,
) -> Result<Assignment, LoweringError> {
    let slot = columns
        .iter()
        .position(|column| query::CatalogColumnId(column.id) == assignment.column)
        .ok_or(LoweringError::Unsupported)?;
    let column = &columns[slot];
    let value = match assignment.value {
        AssignmentValue::Default => lower_default(lowering, column, slot, layout)?,
        AssignmentValue::ArrayElements(elements) => {
            let ty = assignment.target_type.oid();
            let element = ty.array_element().ok_or(LoweringError::Unsupported)?;
            let changes = elements.into_iter().map(|[key, value]| {
                Ok([
                    layout.bind_output(lowering.assignment(&key, sql_types::Oid::INT4.sql_type())?, 0),
                    layout.bind_output(lowering.assignment(&value, element.sql_type())?, 1),
                ])
            }).collect::<Result<Vec<_>, LoweringError>>()?;
            WriteValue::ArrayElements { ty, changes }
        }
        AssignmentValue::Scalar(expr) => WriteValue::Expression(layout.bind_output(
            column.assignment(lowering, &expr, assignment.target_type)?, slot,
        )),
    };
    Ok(Assignment { slot: scalar::InputSlot(slot), value })
}

fn lower_default(
    lowering: &mut Lowering<'_>,
    column: &WriteColumn,
    slot: usize,
    layout: &mut WorkspaceLayout,
) -> Result<WriteValue, LoweringError> {
    let value = match &column.default {
        ColumnDefault::Identity { .. } => return Ok(WriteValue::NextValue),
        ColumnDefault::Absent => ScalarValue::NULL,
        ColumnDefault::Constant(value) => value.clone(),
        ColumnDefault::Expression { value, program } => {
            // An INSERT with many VALUES rows needs one assignment program.
            let (compiled, default_layout) = if let Some(cached) = program.get() {
                cached
            } else {
                let expression = column.assignment(lowering, value, column.sql_type.clone())?;
                program.get_or_init(|| {
                    let mut default_layout = WorkspaceLayout::default();
                    let compiled = default_layout.bind_output(expression, slot);
                    (compiled, default_layout)
                })
            };
            layout.include(default_layout);
            return Ok(WriteValue::Expression(compiled.clone()));
        }
        ColumnDefault::Unsupported => return Err(LoweringError::Unsupported),
    };
    let expression = lowering.constant_assignment(value, column.sql_type.clone())?;
    Ok(WriteValue::Expression(layout.bind_output(expression, slot)))
}
