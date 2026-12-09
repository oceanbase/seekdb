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

use catalog_metadata::FulltextIndex;
use bound_statement::{LiteralForm, FulltextMatch, FulltextMode, BoundPredicate,BoundExpr, BoundQuery, OutputColumn, RelationId, Source, BoundColumnRef};
use sql_types::{column::ScalarType, IntegerType};

use super::{AccessStrategy, OptimizedQuery, ReadStrategy, Unsupported};

pub(crate) fn optimize_fulltext<'sql, I>(
    mut query: BoundQuery<'sql>,
    indexes: impl IntoIterator<Item = FulltextIndex>,
) -> Result<OptimizedQuery<'sql, I>, Unsupported> {
    let Some(Source::Table(relation @ RelationId(0))) = query.sources.single_root() else {
        return Err(Unsupported);
    };
    let relation = *relation;
    let [OutputColumn { expression: BoundExpr::Column(BoundColumnRef::Column(output)), .. }] =
        query.projection.as_slice() else {
        return Err(Unsupported);
    };
    if query.ann.is_some() || output.generated
        || output.relation != relation
        || !matches!(output.ty.scalar, ScalarType::Integer(IntegerType::Signed(_))) {
        return Err(Unsupported);
    }
    let output = output.catalog_id().ok_or(Unsupported)?.0;
    let (column, search) = match_predicate(&query.filter).ok_or(Unsupported)?;
    let matched = FulltextMatch { column, search: search.into() };
    if matched.column.relation != relation {
        return Err(Unsupported);
    }
    let indexed_column = matched.column.catalog_id().ok_or(Unsupported)?;
    let index = indexes.into_iter()
        .filter(|index| index.column == indexed_column.0)
        .min_by_key(|index| index.id)
        .ok_or(Unsupported)?;
    query.filter.clear();
    Ok(OptimizedQuery {
        query,
        strategy: ReadStrategy::Table { relation, access: AccessStrategy::Fulltext { index, matched, output } },
    })
}

pub(crate) fn match_predicate(filter: &[BoundPredicate]) -> Option<(bound_statement::ColumnRef, &[u8])> {
    let [BoundPredicate::Truth(BoundExpr::MatchAgainst { mode: FulltextMode::Natural, columns, search })] =
        filter else {
        return None;
    };
    let [BoundColumnRef::Column(column)] = columns.as_ref() else {
        return None;
    };
    let BoundExpr::Literal(literal) = search.as_ref() else {
        return None;
    };
    if literal.form != LiteralForm::Text {
        return None;
    }
    Some((*column, &literal.bytes))
}
