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

#[derive(Clone)]
pub struct WriteRows {
    pub point: Option<Vec<super::KeyArgument>>,
    pub selection: PrimaryKeySelection,
    pub condition: ExpressionGroup,
}

#[derive(Clone)]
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
