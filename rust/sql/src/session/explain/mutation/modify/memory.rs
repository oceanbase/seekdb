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

//! Retained write targets and their scalar programs. Read inputs carry
//! their own charges on their plan roots.
use super::{PlanningMemory, WritePlan};
use crate::rows::BindingId;
use crate::select::PlanStorage;
use physical_plan::write::{Assignment, WriteOperation, WriteValue};

pub(super) fn write(plan: &WritePlan) -> PlanningMemory {
    let mut storage = PlanStorage::default();
    for arm in plan.merge_actions() {
        storage.fixed(size_of_val(&arm.target));
        storage.write_target(&arm.target);
        for child in storage.vector(&arm.children) {
            storage.write_target(child);
        }
        arm.charge_programs(&mut storage);
    }
    storage.totals
}

impl PlanStorage<'_> {
    pub(in crate::session) fn write_target(&mut self, target: &crate::CompiledWrite<BindingId>) {
        self.write_operation(&target.operation);
        if let Some(slots) = &target.scan_slots {
            self.vector(slots);
        }
        for checks in [&target.checks, &target.visibility] {
            for check in self.vector(checks) {
                self.totals.used_bytes += check.name.len();
                self.totals.allocated_bytes += check.name.capacity();
                self.expressions(&check.conditions);
            }
        }
        if let Some(terms) = &target.terms {
            if let Some(input) = &terms.view_input {
                self.totals += input.plan.planning_memory();
            }
            if let Some(filters) = &terms.view_filters {
                filters.charge_plans(self);
            }
        }
        if let crate::write::ModifyTarget::View(view) = &target.table {
            if let Some(join) = &view.join {
                self.fixed(size_of_val(join.as_ref()));
                self.vector(&join.columns);
                if let Some(filter) = &join.filter {
                    self.expression(filter);
                }
            }
        }
    }

    fn write_operation(&mut self, operation: &WriteOperation) {
        let rows = match operation {
            WriteOperation::Insert { rows, layout, .. } => {
                self.workspace_layout(layout);
                for row in self.vector(rows) {
                    assignments(self, row);
                }
                return;
            }
            WriteOperation::Update {
                rows,
                assignments: values,
                layout,
            } => {
                self.workspace_layout(layout);
                assignments(self, values);
                rows
            }
            WriteOperation::Delete(rows) => rows,
        };
        if let Some(point) = &rows.point {
            for argument in self.vector(point) {
                if let physical_plan::KeyArgument::Value(value) = argument {
                    self.fixed(value.retained_payload_bytes());
                }
            }
        }
        self.expression_group(&rows.condition);
    }
}

fn assignments(storage: &mut PlanStorage<'_>, values: &Vec<Assignment>) {
    for assignment in storage.vector(values) {
        match &assignment.value {
            WriteValue::Expression(expression) => storage.expression(expression),
            WriteValue::Partial(parts) => {
                use sql_types::postgres::AssignmentStep;
                for part in storage.vector(parts) {
                    for step in storage.vector(&part.path) {
                        match step {
                            AssignmentStep::Field { fields, .. } => {
                                storage.vector(fields);
                            }
                            AssignmentStep::Element { index, .. } => storage.expression(index),
                            AssignmentStep::Subscripts { bounds, .. }
                            | AssignmentStep::Jsonb { bounds } => storage.expressions(bounds),
                        }
                    }
                    storage.expression(&part.value);
                }
            }
            WriteValue::NextValue => {}
        }
    }
}
