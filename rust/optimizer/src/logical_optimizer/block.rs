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

//! Borrow the consumers above a projection until we cross its input boundary.
use crate::{JoinScope, LogicalOperator};
use query::{ColumnRef, Expr, SortKey, TargetEntry};

#[derive(Clone, Copy, Default)]
pub(super) struct Block<'a> {
    pub order: &'a [SortKey],
    pub root: bool,
    pub read: bool,
}

impl Block<'_> {
    pub fn visit_inputs<'sql, E>(
        self,
        node: &mut LogicalOperator<'sql>,
        mut visit: impl FnMut(&mut LogicalOperator<'sql>, Block<'_>) -> Result<(), E>,
    ) -> Result<(), E> {
        use LogicalOperator::*;
        match node {
            Order { input, keys, .. } => visit(
                input,
                Block {
                    order: keys,
                    ..self
                },
            ),
            Distinct { input, .. } | Limit { input, .. } | Page { input, .. } => visit(input, self),
            _ => node.visit_inputs(&mut |child| {
                visit(
                    child,
                    Block {
                        read: self.read,
                        ..Block::default()
                    },
                )
            }),
        }
    }

    // OutputRef reads a projected slot. Its producer is checked or replaced
    // by the consuming rule; a direct expression still reads the FROM layout.
    pub fn required_inputs(self) -> usize {
        let mut needed = 0;
        for key in self.order {
            require(&key.expression, &mut needed);
        }
        needed
    }
}

pub(super) fn require(e: &Expr, needed: &mut usize) {
    match e {
        Expr::Column(ColumnRef::Column(v)) => *needed = (*needed).max(v.relation.0 + 1),
        // Outer variables do not make any local suffix live.
        Expr::OuterColumn {
            levels: 1..,
            value: ColumnRef::Column(_),
        } => (),
        Expr::Call {
            function: query::Function::WholeRow(..),
            ..
        }
        | Expr::Column(_)
        | Expr::OuterColumn { .. }
        | Expr::Subquery { .. }
        | Expr::MatchAgainst { .. }
        | Expr::ElasticMatch { .. } => *needed = usize::MAX,
        _ => e.for_each_child(|c| require(c, needed)),
    }
}

pub(crate) fn hidden_targets<'a>(
    columns: &'a [TargetEntry<'_>],
    order: &'a [SortKey],
) -> impl Iterator<Item = &'a Expr> {
    order
        .iter()
        .map(|key| &key.expression)
        .filter(|expr| crate::key_output(columns, expr).is_none())
}

impl LogicalOperator<'_> {
    pub(super) fn join_input(&mut self) -> Option<(&JoinScope, &mut Box<Self>)> {
        match self {
            Self::Project {
                join_scope, input, ..
            }
            | Self::Aggregate {
                join_scope, input, ..
            } => Some((join_scope, input)),
            _ => None,
        }
    }
}
