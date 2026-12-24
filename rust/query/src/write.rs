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
pub use sql_types::postgres::WriteKind;
use ::sql_types::SqlType;

#[derive(Clone, serde::Serialize, serde::Deserialize)]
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

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct Assignment {
    pub column: super::CatalogColumnId,
    pub target_type: SqlType,
    pub value: AssignmentValue,
}

/// The binder keeps the full statement for diagnostics. Once checked, only
/// the default payloads can cross the rule codec and physical plan boundary.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub enum BoundWrite<Insert = InsertValues, Update = UpdateRows, Delete = DeleteRows> {
    Insert(Insert),
    Update(Update),
    Delete(Delete),
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct InsertValues {
    pub rows: Vec<Vec<Assignment>>,
    pub on_conflict_do_nothing: bool,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct UpdateRows {
    pub filter: Vec<Predicate>,
    pub assignments: Vec<Assignment>,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct DeleteRows {
    pub filter: Vec<Predicate>,
}

impl<I, U, D> BoundWrite<I, U, D> {
    pub fn kind(&self) -> WriteKind {
        match self {
            Self::Insert(_) => WriteKind::Insert,
            Self::Update(_) => WriteKind::Update,
            Self::Delete(_) => WriteKind::Delete,
        }
    }
}

impl BoundWrite {
    /// Columns reported to EXPLAIN and to row diagnostics. INSERT uses
    /// the first tuple, including the empty tuple for DEFAULT VALUES.
    pub fn target_list(&self) -> &[Assignment] {
        match self {
            Self::Insert(insert) => insert.rows.first().map_or(&[], Vec::as_slice),
            Self::Update(update) => &update.assignments,
            Self::Delete(_) => &[],
        }
    }

    pub fn filter(&self) -> Option<&[Predicate]> {
        match self {
            Self::Insert(_) => None,
            Self::Update(update) => Some(&update.filter),
            Self::Delete(delete) => Some(&delete.filter),
        }
    }

    /// Visit every scalar input once, in assignment then predicate order.
    /// This includes subscript expressions and every VALUES row.
    pub fn for_each_expr_mut(&mut self, mut visit: impl FnMut(&mut Expr)) {
        let assignment = |a: &mut Assignment| a.value.expressions_mut().into_iter().for_each(&mut visit);
        let filter = match self {
            Self::Insert(InsertValues { rows, .. }) => {
                rows.iter_mut().flatten().for_each(assignment);
                return;
            }
            Self::Update(UpdateRows { assignments, filter }) => {
                assignments.iter_mut().for_each(assignment);
                filter
            }
            Self::Delete(DeleteRows { filter }) => filter,
        };
        for predicate in filter {
            predicate.for_each_child_mut(&mut visit);
        }
    }
}
