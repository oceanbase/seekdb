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

use crate::{FulltextSearch, PrimaryKeyOperand, PrimaryKeySelection};

pub struct Assignment {
    pub slot: InputSlot,
    pub value: Arc<PhysicalExpr>,
}

pub struct WriteRows {
    pub access: WriteAccess,
    pub condition: Vec<Arc<PhysicalExpr>>,
    pub lookups: Vec<FulltextSearch>,
}

pub enum WriteAccess {
    Primary(PrimaryKeySelection),
    PrimaryMatch { key: PrimaryKeyOperand, search: FulltextSearch },
    Fulltext(FulltextSearch),
}

pub enum WriteOperation {
    Insert { rows: Vec<Vec<Assignment>>, duplicate: DuplicateAction },
    Update {
        rows: WriteRows,
        assignments: Vec<Assignment>,
    },
    Delete(WriteRows),
}

pub enum DuplicateAction {
    Error,
    Replace,
    Update(Vec<Assignment>),
}

pub struct JoinedWrite {
    pub on: Vec<Arc<PhysicalExpr>>,
    pub filter: Vec<Arc<PhysicalExpr>>,
    pub right_key_from_left: Option<usize>,
    pub left_join: bool,
    pub targets: [JoinedTarget; 2],
    pub lookups: Vec<crate::FulltextLookup<usize>>,
}

pub enum JoinedTarget {
    Keep,
    Delete,
    Update(Vec<Assignment>),
}
