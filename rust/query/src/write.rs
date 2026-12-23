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
    /// Each write contributes its subscripts followed by its value. Keep
    /// expressions contiguous for parameter binding and rewrite passes.
    ArrayElements { ranks: Vec<usize>, inputs: Vec<Expr> },
}

impl AssignmentValue {
    pub fn expressions(&self) -> &[Expr] {
        match self {
            Self::Default => &[],
            Self::Scalar(expr) => std::slice::from_ref(expr),
            Self::ArrayElements { inputs, .. } => inputs,
        }
    }

    pub fn expressions_mut(&mut self) -> &mut [Expr] {
        match self {
            Self::Default => &mut [],
            Self::Scalar(expr) => std::slice::from_mut(expr),
            Self::ArrayElements { inputs, .. } => inputs,
        }
    }
}

pub struct Assignment {
    pub column: super::CatalogColumnId,
    pub target_type: SqlType,
    pub value: AssignmentValue,
}

pub enum BoundWrite {
    Insert(Vec<Vec<Assignment>>),
    Update {
        filter: Vec<Predicate>,
        assignments: Vec<Assignment>,
    },
    Delete {
        filter: Vec<Predicate>,
    },
}
