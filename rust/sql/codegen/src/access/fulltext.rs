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

use super::AccessStrategy;
use bound_statement::{
    BoundColumnRef, BoundExpr, BoundParameter, BoundPredicate, ColumnRef, FulltextMode,
    LiteralForm, RelationId,
};
use catalog_metadata::FulltextIndex;
use logical_plan::Unsupported;
use sql_types::CollationCoercibility;

pub(crate) fn fulltext_search<I>(
    column: ColumnRef,
    search: &BoundExpr,
    relation: RelationId,
    indexes: impl IntoIterator<Item = FulltextIndex>,
) -> Result<AccessStrategy<I>, Unsupported> {
    if column.relation != relation || column.generated {
        return Err(Unsupported);
    }
    let indexed_column = column.catalog_id().ok_or(Unsupported)?;
    let index = indexes
        .into_iter()
        .filter(|index| index.column == indexed_column.0)
        .min_by_key(|index| index.id)
        .ok_or(Unsupported)?;
    let search = match search {
        BoundExpr::Parameter(BoundParameter::Prepare { index, .. }) => {
            let ty = column
                .ty
                .sql_type(CollationCoercibility::Coercible)
                .ok_or(Unsupported)?;
            BoundExpr::Parameter(BoundParameter::Prepare {
                index: *index,
                expected: Some(ty),
            })
        }
        search => search.clone(),
    };
    Ok(AccessStrategy::Fulltext { index, search })
}

pub(crate) fn match_predicate(
    filter: &[BoundPredicate],
) -> Option<(usize, ColumnRef, &BoundExpr, &BoundExpr)> {
    filter.iter().enumerate().find_map(|(position, predicate)| {
        let BoundPredicate::Truth(expression @ BoundExpr::MatchAgainst {
            mode: FulltextMode::Natural,
            columns,
            search,
        }) = predicate else {
            return None;
        };
        let [BoundColumnRef::Column(column)] = columns.as_ref() else {
            return None;
        };
        let search = search.as_ref();
        match search {
            BoundExpr::Literal(literal) if literal.form == LiteralForm::Text => {
                Some((position, *column, search, expression))
            }
            BoundExpr::Null | BoundExpr::Parameter(_) => Some((position, *column, search, expression)),
            _ => None,
        }
    })
}
