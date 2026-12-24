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

use scalar::{InputSlot, PhysicalExpr};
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

pub struct WriteRows {
    pub point: Option<Vec<super::KeyArgument>>,
    pub selection: PrimaryKeySelection,
    pub condition: Vec<Arc<PhysicalExpr>>,
}

pub enum WriteOperation {
    Insert {
        rows: Vec<Vec<Assignment>>,
        on_conflict_do_nothing: bool,
    },
    Update {
        rows: WriteRows,
        assignments: Vec<Assignment>,
    },
    Delete(WriteRows),
}
