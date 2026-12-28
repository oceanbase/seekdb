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

use catalog_types::FulltextIndex;
use query::{
    ColumnRef, Expr, FulltextMatch, FulltextMode, LiteralForm, Predicate, RelationIndex,
    TargetEntry,
};

use super::AccessMethod;
use crate::Unsupported;

pub(crate) fn fulltext_search(
    matched: FulltextMatch,
    projection: &[TargetEntry<'_>],
    relation: RelationIndex,
    indexes: impl IntoIterator<Item = FulltextIndex>,
) -> Result<AccessMethod, Unsupported> {
    let [
        TargetEntry {
            expression: Expr::Column(ColumnRef::Column(output)),
            ..
        },
    ] = projection
    else {
        return Err(Unsupported);
    };
    if output.generated
        || output.relation != relation
        || !output.column_type.sql_type.is_signed_integer()
    {
        return Err(Unsupported);
    }
    let output = output.catalog_id().ok_or(Unsupported)?.0;
    if matched.column.relation != relation {
        return Err(Unsupported);
    }
    let indexed_column = matched.column.catalog_id().ok_or(Unsupported)?;
    let index = indexes
        .into_iter()
        .filter(|index| index.column == indexed_column.0)
        .min_by_key(|index| index.id)
        .ok_or(Unsupported)?;
    Ok(AccessMethod::Fulltext {
        index,
        matched,
        output,
    })
}

pub fn match_predicate(filter: &[Predicate]) -> Option<(query::Var, &[u8])> {
    let [
        Predicate::Truth(Expr::MatchAgainst {
            mode: FulltextMode::Natural,
            columns,
            search,
        }),
    ] = filter
    else {
        return None;
    };
    let [ColumnRef::Column(column)] = columns.as_ref() else {
        return None;
    };
    let Expr::Literal(literal) = search.as_ref() else {
        return None;
    };
    if literal.form != LiteralForm::Text {
        return None;
    }
    Some((column.clone(), &literal.bytes))
}
