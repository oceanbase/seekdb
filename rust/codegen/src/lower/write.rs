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
    write::{Assignment, WriteOperation, WriteRows, WriteValue},
    PrimaryKeySelection,
};
use query::{AssignmentValue, BoundWrite};
use scalar::{PhysicalExpr, ScalarValue};
use std::sync::Arc;
use sql_types::SqlType;

use super::{Lowering, LoweringError};

pub struct WriteColumn {
    pub key_position: Option<usize>,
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
        program: std::sync::OnceLock<Arc<PhysicalExpr>>,
    },
    Unsupported,
}

pub struct LoweredWrite {
    pub parameter_types: std::collections::BTreeMap<usize, SqlType>,
    pub operation: WriteOperation,
}

pub fn generate_write(
    planned: optimizer::access::OptimizedWrite,
    columns: &[WriteColumn],
) -> Result<LoweredWrite, LoweringError> {
    let write = planned.statement;
    let selection = super::primary_selection(planned.selection);
    let ids = columns.iter().map(|column| column.id).collect::<Vec<_>>();
    let mut lowering = Lowering::new(&ids);
    let operation = match write {
        BoundWrite::Insert { rows, on_conflict_do_nothing } => {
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
            WriteOperation::Insert { rows: compiled, on_conflict_do_nothing }
        }
        BoundWrite::Update {
            filter,
            assignments,
        } => {
            let rows = select_rows(&mut lowering, &filter, selection, columns)?;
            let updates = assignments
                .into_iter()
                .map(|assignment| lower(&mut lowering, columns, assignment))
                .collect::<Result<Vec<_>, _>>()?;
            WriteOperation::Update {
                rows,
                assignments: updates,
            }
        }
        BoundWrite::Delete { filter } => {
            WriteOperation::Delete(select_rows(&mut lowering, &filter, selection, columns)?)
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
    columns: &[WriteColumn],
) -> Result<WriteRows, LoweringError> {
    let point = if matches!(selection, PrimaryKeySelection::Full) && !filter.is_empty() {
        let mut ordered = columns.iter().filter_map(|column| Some((column.key_position?, column))).collect::<Vec<_>>();
        ordered.sort_unstable_by_key(|&(position, _)| position);
        crate::access::point_arguments(filter, ordered.iter().map(|(_, c)| (c.id, &c.sql_type)))
    } else { None };
    let condition = filter
        .iter()
        .map(|test| lowering.predicate(test))
        .collect::<Result<_, _>>()?;
    Ok(WriteRows {
        point,
        selection,
        condition,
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
) -> Result<Assignment, LoweringError> {
    let slot = columns
        .iter()
        .position(|column| query::CatalogColumnId(column.id) == assignment.column)
        .ok_or(LoweringError::Unsupported)?;
    let column = &columns[slot];
    let value = match assignment.value {
        AssignmentValue::Default => lower_default(lowering, column)?,
        AssignmentValue::Partial(edits) => {
            use sql_types::postgres::{AssignmentStep, PartialAssignment};
            let changes = edits.into_iter().map(|edit| {
                let path = edit.path.into_iter().map(|step| Ok(match step {
                    AssignmentStep::Field { slot, fields } => AssignmentStep::Field { slot, fields },
                    AssignmentStep::Jsonb { bounds } => AssignmentStep::Jsonb {
                        bounds: bounds.iter().map(|key| lowering.expression(key)).collect::<Result<_, _>>()?,
                    },
                    AssignmentStep::Subscripts { array, spec, bounds } => AssignmentStep::Subscripts {
                        array, spec,
                        bounds: bounds.iter().map(|key| lowering.assignment(key, sql_types::Oid::INT4.sql_type()))
                            .collect::<Result<_, _>>()?,
                    },
                    AssignmentStep::Element { array, index } => AssignmentStep::Element {
                        array,
                        index: lowering.assignment(&index, sql_types::Oid::INT4.sql_type())?,
                    },
                })).collect::<Result<_, LoweringError>>()?;
                let value = lowering.assignment(&edit.value, edit.target.base_type().clone())?;
                Ok(PartialAssignment { path, target: edit.target, value })
            }).collect::<Result<_, LoweringError>>()?;
            WriteValue::Partial(changes)
        }
        AssignmentValue::Scalar(expr) => WriteValue::Expression(column.assignment(lowering, &expr, assignment.target_type)?),
    };
    Ok(Assignment { slot: scalar::InputSlot(slot), value })
}

fn lower_default(lowering: &mut Lowering<'_>, column: &WriteColumn) -> Result<WriteValue, LoweringError> {
    let value = match &column.default {
        ColumnDefault::Identity { .. } => return Ok(WriteValue::NextValue),
        ColumnDefault::Absent => ScalarValue::NULL,
        ColumnDefault::Constant(value) => value.clone(),
        ColumnDefault::Expression { value, program } => {
            // An INSERT with many VALUES rows needs one assignment program.
            if let Some(compiled) = program.get() {
                return Ok(WriteValue::Expression(compiled.clone()));
            }
            let compiled = column.assignment(lowering, value, column.sql_type.clone())?;
            return Ok(WriteValue::Expression(program.get_or_init(|| compiled).clone()));
        }
        ColumnDefault::Unsupported => return Err(LoweringError::Unsupported),
    };
    lowering.constant_assignment(value, column.sql_type.clone()).map(WriteValue::Expression)
}
