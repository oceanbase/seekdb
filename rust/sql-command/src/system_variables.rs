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

use sql_parser::{GlobalAssignmentScope, GlobalVariableSyntax, Node};

pub struct GlobalVariableUpdate {
    assignments: Vec<GlobalAssignmentScope>,
    administrative: bool,
}

pub trait VariableUpdateService {
    type Error;

    fn apply(&mut self, index: usize, scope: GlobalAssignmentScope) -> Result<(), Self::Error>;
    fn finish(&mut self) -> Result<(), Self::Error>;
}

impl GlobalVariableUpdate {
    pub fn bind(statement: &Node) -> Option<Self> {
        let (assignments, administrative) = match statement.global_variable_settings()? {
            GlobalVariableSyntax::Assignments(assignments) => (assignments, true),
            GlobalVariableSyntax::Transaction { isolation, access } => {
                let count = usize::from(isolation) + usize::from(access);
                (vec![GlobalAssignmentScope::Global; count], false)
            }
        };
        Some(Self {
            assignments,
            administrative,
        })
    }

    pub fn administrative(&self) -> bool {
        self.administrative
    }

    pub fn assignment_count(&self) -> usize {
        self.assignments.len()
    }

    pub fn execute<S: VariableUpdateService>(&self, service: &mut S) -> Result<(), S::Error> {
        for (index, scope) in self.assignments.iter().copied().enumerate() {
            service.apply(index, scope)?;
        }
        service.finish()
    }
}
