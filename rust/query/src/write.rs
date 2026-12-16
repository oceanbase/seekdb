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

use super::{Expr, Predicate};
use ::sql_types::SqlType;

pub enum AssignmentValue {
    Default,
    Scalar(Expr),
    /// Ordered subscript/value pairs for one target. Preserving the rest
    /// of the array is part of the write, not a user SELECT reference.
    ArrayElements(Vec<[Expr; 2]>),
}

impl AssignmentValue {
    pub fn expressions(&self) -> &[Expr] {
        match self {
            Self::Default => &[],
            Self::Scalar(expr) => std::slice::from_ref(expr),
            Self::ArrayElements(changes) => changes.as_flattened(),
        }
    }

    pub fn expressions_mut(&mut self) -> &mut [Expr] {
        match self {
            Self::Default => &mut [],
            Self::Scalar(expr) => std::slice::from_mut(expr),
            Self::ArrayElements(changes) => changes.as_flattened_mut(),
        }
    }
}

pub struct Assignment {
    pub column: super::CatalogColumnId,
    pub target_type: SqlType,
    pub value: AssignmentValue,
}

pub enum BoundWrite {
    Insert {
        rows: Vec<Vec<Assignment>>,
        on_conflict_do_nothing: bool,
    },
    Update {
        filter: Vec<Predicate>,
        assignments: Vec<Assignment>,
    },
    Delete {
        filter: Vec<Predicate>,
    },
}
