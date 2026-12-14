// Copyright (c) 2025 OceanBase.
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

use super::{
    settings_view::{column, text},
    QueryError, SettingsResult,
};
use row_data::Value;
use sql_types::{DomainType, FloatingWidth, IntegerType, IntegerWidth, SqlType};

pub(super) fn describe(
    owner: &native_catalog::relation::CatalogTable,
    index: &native_catalog::relation::Index,
    query: &str,
) -> Result<SettingsResult, QueryError> {
    let flag = |value| text(if value { "t" } else { "f" });
    if query.contains("i.indnullsnotdistinct") {
        let names = [
            "indisunique",
            "indisprimary",
            "indisclustered",
            "indisvalid",
            "condeferrable",
            "condeferred",
            "indisreplident",
            "indnullsnotdistinct",
            "amname",
            "relname",
            "pg_get_expr",
        ];
        let row = vec![
            flag(index.unique),
            flag(false),
            flag(false),
            flag(true),
            flag(false),
            flag(false),
            flag(false),
            flag(false),
            text("btree"),
            text(&owner.name),
            Value::Null,
        ];
        return Ok((
            names
                .iter()
                .map(|name| column(name.as_bytes(), &text("")))
                .collect(),
            vec![row],
        ));
    }
    let storage = query.contains("a.attstorage");
    let stats = query.contains("a.attstattarget");
    let mut names = vec!["attname", "format_type", "is_key", "pg_get_indexdef"];
    if storage {
        names.push("attstorage");
    }
    if stats {
        names.push("attstattarget");
    }
    let mut rows = Vec::new();
    for (slot, attr) in crate::rows::index_attributes(&owner.table, index)?
        .into_iter()
        .enumerate()
    {
        let ty = match attr.ty {
            SqlType::Integer(IntegerType::Signed(IntegerWidth::Bits16 | IntegerWidth::Bits8)) => "smallint",
            SqlType::Integer(IntegerType::Signed(IntegerWidth::Bits64)) => "bigint",
            SqlType::Integer(_) => "integer",
            SqlType::Floating(t) if t.width == FloatingWidth::Single => "real",
            SqlType::Floating(_) => "double precision",
            SqlType::Domain(DomainType::Name) => "cstring",
            SqlType::Text(_) => "text",
            SqlType::Varchar(_) => "character varying",
            SqlType::Char(_) => "character",
            _ => return Err(QueryError::Unsupported),
        };
        let mut values = vec![
            text(&attr.name),
            text(ty),
            text("yes"),
            text(attr.expression.as_ref().unwrap_or(&attr.name)),
        ];
        if storage {
            values.push(text(
                if matches!(attr.ty, SqlType::Varchar(_) | SqlType::Text(_) | SqlType::Char(_)) {
                    "x"
                } else {
                    "p"
                },
            ));
        }
        if stats {
            let target = index
                .statistics
                .iter()
                .find(|(number, _)| usize::from(*number) == slot + 1);
            values.push(target.map_or(Value::Null, |(_, value)| text(value.to_string())));
        }
        rows.push(values);
    }
    Ok((
        names
            .iter()
            .map(|name| column(name.as_bytes(), &text("")))
            .collect(),
        rows,
    ))
}
