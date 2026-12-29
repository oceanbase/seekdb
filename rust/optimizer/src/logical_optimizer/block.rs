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

//! Facts that cannot be recovered by looking at a join or aggregate alone.

use crate::{JoinScope, LogicalPlan};
use query::{Expr, SortKey, TargetEntry};

#[derive(Clone, Copy)]
pub struct BlockSemantics {
    pub joins: JoinScope,
    // Visible expressions remain on the node and are checked at rewrite time.
    pub(super) safe_hidden_targets: bool,
}

impl BlockSemantics {
    pub(crate) fn new(joins: JoinScope, query: &query::Query<'_>) -> Self {
        let safe_hidden_targets = !query.having.is_empty()
            && hidden_targets(&query.projection, &query.order).all(super::having::safe);
        Self {
            joins,
            safe_hidden_targets,
        }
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

impl<'sql> LogicalPlan<'sql> {
    /// Physical join search has its own projection and slot requirements.
    /// Logical placement also works below groups, before output binding.
    pub(super) fn join_input(&mut self) -> Option<(JoinScope, &mut Box<Self>)> {
        match self {
            Self::Project {
                semantics, input, ..
            }
            | Self::Aggregate {
                semantics, input, ..
            } => Some((semantics.joins, input)),
            _ => None,
        }
    }
}
