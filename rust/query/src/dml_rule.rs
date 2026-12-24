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

//! A rule keeps its qualification and ordered actions through binding,
//! catalog storage and resolution. Only the action payload changes.
use super::{BoundWrite, Expr, RelationIndex};
use catalog_types::Oid;

/// Fixed slots in a bound action. Only the target allows unqualified fields.
pub const TARGET: RelationIndex = RelationIndex(0);
pub const OLD: RelationIndex = RelationIndex(1);
pub const NEW: RelationIndex = RelationIndex(2);

#[derive(serde::Serialize, serde::Deserialize)]
pub struct Action<T = Oid> {
    pub target: T,
    pub only: bool,
    /// WHERE on a source-free INSERT SELECT. It never suppresses the event.
    pub filter: Option<Expr>,
    pub statement: BoundWrite,
}

/// Catalog resolution supplies the actions. The rewriter owns ordering,
/// suppression and recursion, independent of how the actions are resolved.
pub struct DmlRule<A> {
    pub instead: bool,
    pub condition: Option<Expr>,
    /// DO NOTHING has no actions, but may still suppress the original write.
    pub actions: Vec<A>,
}

impl<A> DmlRule<A> {
    pub fn replaces_original(&self) -> bool {
        self.instead && self.condition.is_none()
    }

    pub fn try_map_actions<B, E>(self, map: impl FnMut(A) -> Result<B, E>) -> Result<DmlRule<B>, E> {
        Ok(DmlRule {
            instead: self.instead,
            condition: self.condition,
            actions: self.actions.into_iter().map(map).collect::<Result<_, _>>()?,
        })
    }
}
