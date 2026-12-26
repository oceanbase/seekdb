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

use physical_expr::{ExpressionGroup, InputSlot, PhysicalExpr, WorkspaceLayout};
use std::sync::Arc;

use super::PrimaryKeySelection;

#[derive(Clone)]
pub enum WriteValue {
    Expression(Arc<PhysicalExpr>),
    Partial(Vec<sql_types::postgres::PartialAssignment<Arc<PhysicalExpr>>>),
    NextValue,
}

#[derive(Clone)]
pub struct Assignment {
    pub slot: InputSlot,
    pub value: WriteValue,
}

impl Assignment {
    /// Bind every expression against the destination column, including the
    /// subscripts and JSON keys needed to update part of an existing value.
    pub fn bind(&mut self, layout: &mut WorkspaceLayout) {
        use sql_types::postgres::AssignmentStep;
        let mut bind = |expression: &mut Arc<PhysicalExpr>| {
            *expression = layout.bind_output(expression.clone(), self.slot.0);
        };
        match &mut self.value {
            WriteValue::Expression(expression) => bind(expression),
            WriteValue::Partial(changes) => {
                for change in changes {
                    for step in &mut change.path {
                        match step {
                            AssignmentStep::Field { .. } => {}
                            AssignmentStep::Element { index, .. } => bind(index),
                            AssignmentStep::Jsonb { bounds }
                            | AssignmentStep::Subscripts { bounds, .. } => {
                                for bound in bounds {
                                    bind(bound);
                                }
                            }
                        }
                    }
                    bind(&mut change.value);
                }
            }
            WriteValue::NextValue => {}
        }
    }
}

pub struct WriteRows {
    pub point: Option<Vec<super::KeyArgument>>,
    pub selection: PrimaryKeySelection,
    pub condition: ExpressionGroup,
}

pub enum WriteOperation {
    Insert {
        rows: Vec<Vec<Assignment>>,
        on_conflict_do_nothing: bool,
        layout: WorkspaceLayout,
    },
    Update {
        rows: WriteRows,
        assignments: Vec<Assignment>,
        layout: WorkspaceLayout,
    },
    Delete(WriteRows),
}

#[test]
fn partial_assignment_binds_the_index_and_value_to_the_destination_column() {
    use values::ScalarValue;
    use sql_types::postgres::{AssignmentStep, Oid, PartialAssignment};

    let integer = |value| PhysicalExpr::constant(ScalarValue::bigint(value), Oid::INT8.sql_type());
    let mut assignment = Assignment {
        slot: InputSlot(3),
        value: WriteValue::Partial(vec![PartialAssignment {
            path: vec![AssignmentStep::Element {
                array: Oid::INT8_ARRAY,
                index: integer(2),
            }],
            target: Oid::INT8.sql_type(),
            value: integer(42),
        }]),
    };
    let mut layout = WorkspaceLayout::default();
    assignment.bind(&mut layout);
    let WriteValue::Partial(changes) = assignment.value else {
        unreachable!()
    };
    let AssignmentStep::Element { index, .. } = &changes[0].path[0] else {
        unreachable!()
    };
    let workspace = layout.workspace(0);
    physical_expr::with_standalone_context(|context| {
        let row = workspace.row(&context).unwrap();
        for (expr, expected) in [(index, 2), (&changes[0].value, 42)] {
            assert_eq!(
                row.evaluate_output(expr, |_, _| unreachable!(), &[], &context),
                Ok((3, ScalarValue::bigint(expected))),
            );
        }
    });
}
