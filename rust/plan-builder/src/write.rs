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

use optimizer::logical_plan::Modification;
use physical_expr::{ExpressionGroup, InputSlot, PhysicalExpr, WorkspaceLayout};
use physical_plan::{
    KeyArgument, PrimaryKeySelection,
    write::{Assignment, WriteOperation, WriteRows, WriteValue},
};
use query::AssignmentValue;
use sql_types::SqlType;
use std::sync::Arc;
use values::ScalarValue;

use super::PlanBuildError;
use expression_builder::PhysicalExprBuilder;

pub struct WriteColumn {
    pub key_position: Option<usize>,
    pub id: u64,
    pub sql_type: SqlType,
    pub default: ColumnDefault,
}

pub enum ColumnDefault {
    Absent,
    Identity {
        always: bool,
    },
    Constant(ScalarValue),
    Expression {
        value: Arc<query::Expr>,
        program: std::sync::OnceLock<Arc<PhysicalExpr>>,
    },
    Unsupported,
}

pub struct BuiltWrite {
    pub driver_filter: Option<Arc<PhysicalExpr>>,
    pub delete_key: Option<optimizer::physical_planner::write::PrimaryKeyLookup>,
    pub parameter_types: std::collections::BTreeMap<usize, SqlType>,
    pub operation: WriteOperation,
}

pub fn build_write(
    plan: optimizer::LogicalPlan<'_>,
    columns: &[WriteColumn],
    driver_columns: &[u64],
) -> Result<BuiltWrite, PlanBuildError> {
    let (
        optimizer::LogicalOperator::Modify {
            command,
            strategy: Some(planned),
        },
        discarded,
        (),
    ) = plan.into_parts()
    else {
        return Err(PlanBuildError::Unsupported);
    };
    if !discarded.is_empty() {
        return Err(PlanBuildError::Unsupported);
    }
    let write = *command;
    let selection = planned.selection;
    let ids = columns.iter().map(|column| column.id).collect::<Vec<_>>();
    let mut builder = PhysicalExprBuilder::new(&ids);
    let mut driver_filter = None;
    let operation =
        match write {
            Modification::Insert(query::InsertValues {
                rows,
                on_conflict_do_nothing,
            }) => {
                let mut compiled = Vec::with_capacity(rows.len());
                let mut layout = WorkspaceLayout::default();
                for row in rows {
                    let mut row = row
                        .into_iter()
                        .map(|assignment| build_assignment(&mut builder, columns, assignment))
                        .collect::<Result<Vec<_>, _>>()?;
                    for (slot, column) in columns.iter().enumerate() {
                        if !matches!(column.default, ColumnDefault::Absent)
                            && !row.iter().any(|assignment| assignment.slot.0 == slot)
                        {
                            row.push(Assignment {
                                slot: InputSlot(slot),
                                value: build_default(&mut builder, column)?,
                            });
                        }
                    }
                    // Rows run sequentially and share the same argument storage.
                    let mut row_layout = WorkspaceLayout::default();
                    for assignment in &mut row {
                        assignment.bind(&mut row_layout);
                    }
                    layout.include(&row_layout);
                    compiled.push(row);
                }
                WriteOperation::Insert {
                    rows: compiled,
                    on_conflict_do_nothing,
                    layout,
                }
            }
            Modification::Update {
                rows:
                    query::UpdateRows {
                        filter,
                        assignments,
                    },
                driver_filter: restriction,
            } => {
                driver_filter = restriction
                    .map(|test| {
                        expression_builder::build_row_expression(
                            &query::Expr::Predicate(test),
                            driver_columns,
                        )
                    })
                    .transpose()?;

                let rows = select_rows(&mut builder, &filter, selection, planned.point)?;
                let mut updates = assignments
                    .into_iter()
                    .map(|assignment| build_assignment(&mut builder, columns, assignment))
                    .collect::<Result<Vec<_>, _>>()?;
                let mut layout = WorkspaceLayout::default();
                for assignment in &mut updates {
                    assignment.bind(&mut layout);
                }
                WriteOperation::Update {
                    rows,
                    layout,
                    assignments: updates,
                }
            }
            Modification::Delete(query::DeleteRows { filter }) => WriteOperation::Delete(
                select_rows(&mut builder, &filter, selection, planned.point)?,
            ),
        };
    Ok(BuiltWrite {
        driver_filter,
        delete_key: planned.delete_key,
        parameter_types: builder.parameter_types(),
        operation,
    })
}

fn select_rows(
    builder: &mut PhysicalExprBuilder<'_>,
    filter: &[query::Predicate],
    selection: PrimaryKeySelection,
    point: Option<Vec<KeyArgument>>,
) -> Result<WriteRows, PlanBuildError> {
    let condition = filter
        .iter()
        .map(|test| builder.predicate(test))
        .collect::<Result<_, _>>()?;
    Ok(WriteRows {
        point,
        selection,
        condition: ExpressionGroup::predicates(condition),
    })
}

impl WriteColumn {
    fn assignment(
        &self,
        builder: &mut PhysicalExprBuilder<'_>,
        value: &query::Expr,
        target: SqlType,
    ) -> Result<Arc<PhysicalExpr>, PlanBuildError> {
        // The binder already coerced the value to numeric. An unconstrained
        // numeric has no fixed scale, even though its physical slot has limits.
        if Some(&self.sql_type).is_some_and(|ty| {
            let ty = ty.base_type();
            ty.builtin() == Some(sql_types::postgres::Oid::NUMERIC) && ty.typmod() == -1
        }) {
            builder.expression(value)
        } else {
            builder.assignment(value, target)
        }
    }
}

fn build_assignment(
    builder: &mut PhysicalExprBuilder<'_>,
    columns: &[WriteColumn],
    assignment: query::Assignment,
) -> Result<Assignment, PlanBuildError> {
    let slot = columns
        .iter()
        .position(|column| query::CatalogColumnId(column.id) == assignment.column)
        .ok_or(PlanBuildError::Unsupported)?;
    let column = &columns[slot];
    let value = match assignment.value {
        AssignmentValue::Default => build_default(builder, column)?,
        AssignmentValue::Partial(edits) => {
            use sql_types::postgres::{AssignmentStep, PartialAssignment};
            let changes = edits
                .into_iter()
                .map(|edit| {
                    let path = edit
                        .path
                        .into_iter()
                        .map(|step| {
                            Ok(match step {
                                AssignmentStep::Field { slot, fields } => {
                                    AssignmentStep::Field { slot, fields }
                                }
                                AssignmentStep::Jsonb { bounds } => AssignmentStep::Jsonb {
                                    bounds: bounds
                                        .iter()
                                        .map(|key| builder.expression(key))
                                        .collect::<Result<_, _>>()?,
                                },
                                AssignmentStep::Subscripts {
                                    array,
                                    spec,
                                    bounds,
                                } => AssignmentStep::Subscripts {
                                    array,
                                    spec,
                                    bounds: bounds
                                        .iter()
                                        .map(|key| {
                                            builder.assignment(key, sql_types::Oid::INT4.sql_type())
                                        })
                                        .collect::<Result<_, _>>()?,
                                },
                                AssignmentStep::Element { array, index } => {
                                    AssignmentStep::Element {
                                        array,
                                        index: builder
                                            .assignment(&index, sql_types::Oid::INT4.sql_type())?,
                                    }
                                }
                            })
                        })
                        .collect::<Result<_, PlanBuildError>>()?;
                    let value = builder.assignment(&edit.value, edit.target.base_type().clone())?;
                    Ok(PartialAssignment {
                        path,
                        target: edit.target,
                        value,
                    })
                })
                .collect::<Result<_, PlanBuildError>>()?;
            WriteValue::Partial(changes)
        }
        AssignmentValue::Scalar(expr) => {
            WriteValue::Expression(column.assignment(builder, &expr, assignment.target_type)?)
        }
    };
    Ok(Assignment {
        slot: InputSlot(slot),
        value,
    })
}

fn build_default(
    builder: &mut PhysicalExprBuilder<'_>,
    column: &WriteColumn,
) -> Result<WriteValue, PlanBuildError> {
    let value = match &column.default {
        ColumnDefault::Identity { .. } => return Ok(WriteValue::NextValue),
        ColumnDefault::Absent => ScalarValue::NULL,
        ColumnDefault::Constant(value) => value.clone(),
        ColumnDefault::Expression { value, program } => {
            // An INSERT with many VALUES rows needs one assignment program.
            if let Some(compiled) = program.get() {
                return Ok(WriteValue::Expression(compiled.clone()));
            }
            let compiled = column.assignment(builder, value, column.sql_type.clone())?;
            return Ok(WriteValue::Expression(
                program.get_or_init(|| compiled).clone(),
            ));
        }
        ColumnDefault::Unsupported => return Err(PlanBuildError::Unsupported),
    };
    builder
        .constant_assignment(value, column.sql_type.clone())
        .map(WriteValue::Expression)
}
