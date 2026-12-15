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

use crate::{CommonTableExpr, BoundDelete, BoundInsert, BoundUpdate, Predicate};

pub(crate) type Source = query::Source<Predicate>;
pub(crate) type Sources = query::Sources<Predicate>;

pub enum BoundStatement<'sql> {
    Query(Query<'sql>),
    Delete(BoundDelete<'sql>),
    Insert(BoundInsert<'sql>),
    Update(BoundUpdate<'sql>),
}

pub struct BoundWriteFrom<'sql> {
    pub common_tables: Vec<CommonTableExpr<'sql>>,
    pub relations: Vec<RangeTableEntry<'sql>>,
    pub sources: Sources,
    pub subqueries: Vec<Query<'sql>>,
}

pub use query::{Query, ValuesColumn, RangeTableEntry, RelationRef};

pub use query::TargetEntry;

pub use query::ConcatSyntax;

pub use query::BitwiseOperator;
