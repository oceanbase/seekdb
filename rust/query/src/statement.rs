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

//! Shared statement shape. The binder owns deferred diagnostics, while
//! the rewriter and planner work with validated operands. Keeping payloads
//! typed lets each stage restrict the commands it can actually accept.

use super::{BoundQuery, CommonTableExpr, Predicate, RangeTableEntry, SetInput, Sources};

pub enum BoundStatement<Select, Write, Merge = BoundMerge<Write>> {
    Select(Select),
    Write(Write),
    Merge(Merge),
}

/// A MERGE has at least one action. They share one candidate stream and
/// cannot be treated as independent rewrite products.
pub struct BoundMerge<Action> {
    pub first: Action,
    pub remaining: Vec<Action>,
}

impl<Action> BoundMerge<Action> {
    pub fn try_bind<Input, E>(
        first: Input,
        remaining: impl IntoIterator<Item = Input>,
        mut bind: impl FnMut(Input) -> Result<Action, E>,
    ) -> Result<Self, E> {
        let first = bind(first)?;
        let remaining = remaining.into_iter().map(bind).collect::<Result<_, _>>()?;
        Ok(Self { first, remaining })
    }
}

/// A mutable view of the relational scope shared by SELECT, UPDATE and
/// DELETE. Borrowing the fields preserves the owning statement's layout.
pub struct QueryBlock<'a, 'sql> {
    pub relations: &'a mut Vec<RangeTableEntry<'sql>>,
    pub sources: &'a mut Sources<Predicate>,
    pub filter: &'a mut [Predicate],
    pub subqueries: &'a mut [BoundQuery<'sql>],
    pub common_tables: &'a mut [CommonTableExpr<'sql>],
    pub set: Option<&'a mut SetInput<'sql>>,
}

impl<'sql> BoundQuery<'sql> {
    pub fn block_mut(&mut self) -> QueryBlock<'_, 'sql> {
        QueryBlock {
            relations: &mut self.relations,
            sources: &mut self.sources,
            filter: &mut self.filter,
            subqueries: &mut self.subqueries,
            common_tables: &mut self.common_tables,
            set: self.set.as_deref_mut().map(|set| &mut set.input),
        }
    }
}

impl<'a, 'sql> QueryBlock<'a, 'sql> {
    /// Range entries are handled separately. A view can change the
    /// authorization context, while a derived table introduces a scope.
    pub fn nested_queries(self) -> impl Iterator<Item = &'a mut BoundQuery<'sql>> {
        let (compound, recursive): (&mut [_], &mut [_]) = match self.set {
            Some(SetInput::Compound(branches)) => (branches.as_mut_slice(), &mut []),
            Some(SetInput::Recursive(branches, _)) => (&mut [], &mut branches[..]),
            Some(SetInput::Values { .. }) | None => (&mut [], &mut []),
        };
        self.subqueries
            .iter_mut()
            .chain(self.common_tables.iter_mut().map(|cte| &mut cte.query))
            .chain(compound.iter_mut().map(|branch| &mut branch.query))
            .chain(recursive)
    }
}
