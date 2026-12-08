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

use sql_logical_plan::{Expression, FulltextMatch, LiteralForm, Predicate, ValueRef};
use sql_parser::FulltextMode;

pub(crate) fn consume_match(filter: &mut Vec<Predicate>) -> Option<FulltextMatch> {
    let [Predicate::Truth(Expression::MatchAgainst { mode: FulltextMode::Natural, columns, search })] =
        filter.as_slice() else {
        return None;
    };
    let [ValueRef::Column(column)] = columns.as_ref() else {
        return None;
    };
    let Expression::Literal(literal) = search.as_ref() else {
        return None;
    };
    if literal.form != LiteralForm::Text {
        return None;
    }
    let result = FulltextMatch { column: *column, search: literal.bytes.clone().into() };
    filter.clear();
    Some(result)
}
