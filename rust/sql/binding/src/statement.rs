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

use crate::{BoundCommonTable, BoundDelete, BoundInsert, BoundUpdate, BoundPredicate};

pub type Source = bound_statement::Source<BoundPredicate>;
pub type Sources = bound_statement::Sources<BoundPredicate>;

pub enum BoundStatement<'sql, E> {
    Query(BoundQuery<'sql>),
    Delete(BoundDelete<'sql, E>),
    Insert(BoundInsert<'sql, E>),
    Update(BoundUpdate<'sql, E>),
}

pub struct BoundWriteFrom<'sql> {
    pub common_tables: Vec<BoundCommonTable<'sql>>,
    pub relations: Vec<BoundRelation<'sql>>,
    pub sources: Sources,
    pub subqueries: Vec<BoundQuery<'sql>>,
}

pub use bound_statement::{BoundQuery, BoundValuesColumn, BoundRelation, BoundTable};

pub use bound_statement::OutputColumn;

pub use bound_statement::ConcatSyntax;

pub use bound_statement::BitwiseOperator;
