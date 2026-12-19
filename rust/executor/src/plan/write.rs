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

use scalar::{ExpressionGroup, InputSlot, PhysicalExpr, WorkspaceLayout};
use std::sync::Arc;

use super::PrimaryKeySelection;

pub enum WriteValue {
    Expression(Arc<PhysicalExpr>),
    ArrayElements {
        ty: sql_types::Oid,
        changes: Vec<[Arc<PhysicalExpr>; 2]>,
    },
    NextValue,
}

pub struct Assignment {
    pub slot: InputSlot,
    pub value: WriteValue,
}

pub struct WriteRows {
    pub selection: PrimaryKeySelection,
    pub condition: ExpressionGroup,
}

pub enum WriteOperator {
    Insert {
        rows: Vec<Vec<Assignment>>,
        layout: WorkspaceLayout,
    },
    Update {
        rows: WriteRows,
        assignments: Vec<Assignment>,
        layout: WorkspaceLayout,
    },
    Delete(WriteRows),
}
