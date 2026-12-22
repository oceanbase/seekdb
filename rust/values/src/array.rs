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

//! Comparisons that require resolved element declarations or SQL values.
use crate::Decimal;
use sql_types::{postgres::Array, Oid, SqlType};
use std::cmp::Ordering;

pub fn supports_builtin(oid: Oid) -> bool {
    Array::supports_order(oid) || matches!(oid, Oid::NUMERIC_ARRAY | Oid::JSONB_ARRAY)
}

pub fn supports_order(ty: &SqlType) -> bool {
    ty.builtin().is_some_and(supports_builtin) || ty.enum_element().is_some()
}

pub(crate) fn compare(ty: &SqlType, left: &[u8], right: &[u8]) -> Option<Ordering> {
    // Enum arrays store OIDs, not labels. The declared rank determines order.
    let oid = ty.builtin().unwrap_or(Oid::TEXT_ARRAY);
    let parse = |bytes: &[u8]| Array::parse(std::str::from_utf8(bytes).ok()?, oid);
    let (a, b) = (parse(left)?, parse(right)?);
    if let Some(element) = ty.enum_element() {
        let members = element.enum_members()?;
        let rank = |s: &str| members.rank(Oid(s.parse().ok()?));
        return a.compare_by(&b, |x, y| Some(rank(x)?.cmp(&rank(y)?)));
    }
    match oid {
        Oid::NUMERIC_ARRAY => a.compare_by(&b, |x, y| {
            Some(
                Decimal::postgres_input(x)
                    .ok()?
                    .compare(&Decimal::postgres_input(y).ok()?),
            )
        }),
        Oid::JSONB_ARRAY => a.compare_by(&b, |x, y| json::postgres::compare(x, y).ok()),
        _ => a.compare(&b, oid),
    }
}
