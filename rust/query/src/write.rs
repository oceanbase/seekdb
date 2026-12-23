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
    /// Preserve unassigned fields and elements without adding SELECT references.
    Partial(Vec<sql_types::postgres::PartialAssignment<Expr>>),
}

impl AssignmentValue {
    pub fn expressions(&self) -> Vec<&Expr> {
        use sql_types::postgres::AssignmentStep;
        match self {
            Self::Default => Vec::new(),
            Self::Scalar(expr) => vec![expr],
            Self::Partial(changes) => changes.iter().flat_map(|change| {
                change.path.iter().flat_map(|step| match step {
                    AssignmentStep::Element { index, .. } => std::slice::from_ref(index),
                    AssignmentStep::Subscripts { bounds, .. } | AssignmentStep::Jsonb { bounds } => bounds.as_slice(),
                    AssignmentStep::Field { .. } => &[],
                }).chain(std::iter::once(&change.value))
            }).collect(),
        }
    }
    pub fn expressions_mut(&mut self) -> Vec<&mut Expr> {
        use sql_types::postgres::AssignmentStep;
        match self {
            Self::Default => Vec::new(),
            Self::Scalar(expr) => vec![expr],
            Self::Partial(changes) => changes.iter_mut().flat_map(|change| {
                change.path.iter_mut().flat_map(|step| match step {
                    AssignmentStep::Element { index, .. } => std::slice::from_mut(index),
                    AssignmentStep::Subscripts { bounds, .. } | AssignmentStep::Jsonb { bounds } => bounds.as_mut_slice(),
                    AssignmentStep::Field { .. } => &mut [],
                }).chain(std::iter::once(&mut change.value))
            }).collect(),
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
