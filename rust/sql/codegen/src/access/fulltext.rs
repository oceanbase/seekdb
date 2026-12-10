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

use bound_statement::{
    BoundColumnRef, BoundExpr, BoundParameter, BoundPredicate, ColumnRef, FulltextMode,
    LiteralForm, RelationId,
};
use catalog_metadata::FulltextIndex;
use logical_plan::Unsupported;
use sql_types::CollationCoercibility;

#[derive(Clone, Copy)]
pub(crate) struct FulltextMatch<'a> {
    pub(crate) column: ColumnRef,
    search: &'a BoundExpr,
    mode: FulltextMode,
}

pub(crate) struct FulltextAccess {
    pub(crate) index: FulltextIndex,
    pub(crate) search: BoundExpr,
    pub(crate) mode: FulltextMode,
}

pub(crate) fn fulltext_search<'a>(
    matched: FulltextMatch<'_>,
    relation: RelationId,
    indexes: impl IntoIterator<Item = &'a FulltextIndex>,
) -> Result<FulltextAccess, Unsupported> {
    let FulltextMatch { column, search, mode } = matched;
    if column.relation != relation || column.generated {
        return Err(Unsupported);
    }
    let indexed_column = column.catalog_id().ok_or(Unsupported)?;
    let index = indexes
        .into_iter()
        .filter(|index| index.column == indexed_column.0)
        .min_by_key(|index| index.id)
        .cloned()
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
    Ok(FulltextAccess { index, search, mode })
}

pub(crate) fn match_predicate(filter: &[BoundPredicate]) -> Option<(usize, &BoundExpr, FulltextMatch<'_>)> {
    filter.iter().enumerate().find_map(|(position, predicate)| {
        let BoundPredicate::Truth(expression) = predicate else { return None };
        Some((position, expression, match_expression(expression)?))
    })
}

pub(crate) fn match_expression(expression: &BoundExpr) -> Option<FulltextMatch<'_>> {
    let BoundExpr::MatchAgainst { mode: mode @ (FulltextMode::Natural | FulltextMode::Boolean | FulltextMode::Phrase), columns, search } = expression
        else { return None };
    let [BoundColumnRef::Column(column)] = columns.as_ref() else { return None };
    let search = search.as_ref();
    let matched = FulltextMatch { column: *column, search, mode: *mode };
    match search {
        BoundExpr::Literal(literal) if literal.form == LiteralForm::Text => Some(matched),
        BoundExpr::Null | BoundExpr::Parameter(_) => Some(matched),
        _ => None,
    }
}
