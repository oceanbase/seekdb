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

use sql_logical_plan::{Expression, LogicalQuery, OutputColumn, RelationId, Source, ValueRef};
use sql_types::{column::ScalarType, IntegerType};

use crate::{AccessStrategy, OptimizedQuery, ReadStrategy, Unsupported};

pub struct FulltextIndex {
    pub id: u64,
    pub version: i64,
    pub name: Vec<u8>,
    pub column: u64,
}

pub fn optimize_fulltext<'sql, I>(
    mut query: LogicalQuery<'sql>,
    indexes: impl IntoIterator<Item = FulltextIndex>,
) -> Result<OptimizedQuery<'sql, I>, Unsupported> {
    let Some(Source::Table(relation @ RelationId(0))) = query.sources.single_root() else {
        return Err(Unsupported);
    };
    let relation = *relation;
    let [OutputColumn { expression: Expression::Column(ValueRef::Column(output)), .. }] =
        query.projection.as_slice() else {
        return Err(Unsupported);
    };
    if !query.filter.is_empty() || query.ann.is_some() || output.generated
        || output.relation != relation
        || !matches!(output.ty.scalar, ScalarType::Integer(IntegerType::Signed(_))) {
        return Err(Unsupported);
    }
    let output = output.id;
    let matched = query.fulltext.take().ok_or(Unsupported)?;
    if matched.column.relation != relation {
        return Err(Unsupported);
    }
    let index = indexes.into_iter()
        .filter(|index| index.column == matched.column.id)
        .min_by_key(|index| index.id)
        .ok_or(Unsupported)?;
    Ok(OptimizedQuery {
        query,
        strategy: ReadStrategy::Table { relation, access: AccessStrategy::Fulltext { index, matched, output } },
    })
}
