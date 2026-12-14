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
use binding::bound::{LiteralForm, FulltextMatch, FulltextMode, BoundPredicate,BoundExpr, OutputColumn, RelationId, BoundColumnRef};
use sql_types::{column::ScalarType, IntegerType};

use crate::logical_plan::Unsupported;
use super::AccessStrategy;

pub(crate) fn fulltext_search<I>(
    matched: FulltextMatch, projection: &[OutputColumn<'_>], relation: RelationId,
    indexes: impl IntoIterator<Item = FulltextIndex>,
) -> Result<AccessStrategy<I>, Unsupported> {
    let [OutputColumn { expression: BoundExpr::Column(BoundColumnRef::Column(output)), .. }] =
        projection else {
        return Err(Unsupported);
    };
    if output.generated
        || output.relation != relation
        || !matches!(output.column_type.scalar, ScalarType::Integer(IntegerType::Signed(_))) {
        return Err(Unsupported);
    }
    let output = output.catalog_id().ok_or(Unsupported)?.0;
    if matched.column.relation != relation {
        return Err(Unsupported);
    }
    let indexed_column = matched.column.catalog_id().ok_or(Unsupported)?;
    let index = indexes.into_iter()
        .filter(|index| index.column == indexed_column.0)
        .min_by_key(|index| index.id)
        .ok_or(Unsupported)?;
    Ok(AccessStrategy::Fulltext { index, matched, output })
}

pub(crate) fn match_predicate(filter: &[BoundPredicate]) -> Option<(binding::bound::ColumnRef, &[u8])> {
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
