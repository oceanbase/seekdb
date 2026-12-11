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

use crate::{BoundExpr, BoundPredicate};
use sql_types::SqlType;

pub enum AssignmentValue {
    Default,
    Scalar(BoundExpr),
}

pub struct Assignment {
    pub column: crate::CatalogColumnId,
    pub target_type: SqlType,
    pub value: AssignmentValue,
}

pub enum BoundWrite {
    Insert { rows: Vec<Vec<Assignment>>, duplicate: DuplicateAction },
    Update {
        filter: Vec<BoundPredicate>,
        assignments: Vec<Assignment>,
    },
    Delete {
        filter: Vec<BoundPredicate>,
    },
}

pub enum DuplicateAction {
    Error,
    Replace,
    Update(Vec<Assignment>),
}
