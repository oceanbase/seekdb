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

//! An ordered lookup on a recursive term retains the base column identity
//! and work-table output ordinal. The builder binds the base input layout.
pub enum Strategy {
    Scan,
    Lookup { column: u64, output: usize },
}

pub(super) fn select(
    position: Option<usize>,
    filter: &[query::Predicate],
    width: usize,
) -> Strategy {
    let Some(position) = position else {
        return Strategy::Scan;
    };
    filter
        .iter()
        .find_map(|test| {
            let query::Predicate::Compare {
                operator,
                left: query::Expr::Column(query::ColumnRef::Column(l)),
                right: query::Expr::Column(query::ColumnRef::Column(r)),
                ..
            } = test
            else {
                return None;
            };
            if crate::access::key_comparison(*operator) != Some(sql_types::postgres::Comparison::Eq)
                || l.relation == r.relation
                || !l.column_type.sql_type.is_signed_integer()
                || !r.column_type.sql_type.is_signed_integer()
            {
                return None;
            }
            let (base, work) = if l.relation.0 == position {
                (l, r)
            } else {
                (r, l)
            };
            let id = base.catalog_id()?.0;
            let work_slot = match work.identity {
                query::ColumnIdentity::Output(i) => i.0,
                query::ColumnIdentity::Catalog(i) => i.0.checked_sub(1)? as usize,
                _ => return None,
            };
            (work_slot < width).then_some(Strategy::Lookup {
                column: id,
                output: work_slot,
            })
        })
        .unwrap_or(Strategy::Scan)
}
