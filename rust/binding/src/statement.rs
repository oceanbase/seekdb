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

//! Bound statements, relation metadata and expressions produced by name and type resolution.

use crate::{BoundDelete, BoundInsert, BoundUpdate, CommonTableExpr, Predicate};

pub(crate) type Source = query::Source<Predicate>;
pub(crate) type Sources = query::Sources<Predicate>;

pub type BoundStatement<'sql> = query::BoundStatement<query::BoundQuery<'sql>, Write<'sql>>;
pub type Write<'sql> = query::BoundWrite<BoundInsert<'sql>, BoundUpdate<'sql>, BoundDelete<'sql>>;

pub struct BoundWriteFrom<'sql> {
    pub common_tables: Vec<CommonTableExpr<'sql>>,
    pub relations: Vec<RangeTableEntry<'sql>>,
    pub sources: Sources,
    pub subqueries: Vec<Query<'sql>>,
}

pub use query::{Query, RangeTableEntry, RelationRef};

pub use query::TargetEntry;

impl<'sql> BoundWriteFrom<'sql> {
    fn block_mut<'a>(
        &'a mut self,
        filter: &'a mut error::Result<Option<Vec<Predicate>>>,
    ) -> Result<Option<query::QueryBlock<'a, 'sql>>, &'a error::Error> {
        // Defer reporting the diagnostic to the caller, preserving assignment error precedence.
        let filter = filter.as_mut().map_err(|e| &*e)?;
        Ok(filter.as_deref_mut().map(|filter| query::QueryBlock {
            relations: &mut self.relations,
            sources: &mut self.sources,
            filter,
            subqueries: &mut self.subqueries,
            common_tables: &mut self.common_tables,
            set: None,
        }))
    }
}

impl<'sql> BoundUpdate<'sql> {
    pub fn block_mut(&mut self) -> Result<Option<query::QueryBlock<'_, 'sql>>, &error::Error> {
        self.from.block_mut(&mut self.filter)
    }
}

impl<'sql> BoundDelete<'sql> {
    pub fn block_mut(&mut self) -> Result<Option<query::QueryBlock<'_, 'sql>>, &error::Error> {
        self.from.block_mut(&mut self.filter)
    }
}
