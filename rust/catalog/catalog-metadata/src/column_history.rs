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

/// The stored column type and collation numbers come from the catalog schema.
pub enum ColumnKind {
    Signed(sql_types::IntegerWidth),
    Varbinary,
    Utf8mb4,
    Other,
}

pub fn column_kind(column_type: i64, collation: i64) -> ColumnKind {
    if let Some(sql_types::IntegerType::Signed(width)) = catalog_integer_type(column_type) {
        return ColumnKind::Signed(width);
    }
    match (column_type, collation) {
        (22, 63) => ColumnKind::Varbinary,
        (22, 45) => ColumnKind::Utf8mb4,
        _ => ColumnKind::Other,
    }
}

pub fn catalog_integer_type(physical_id: i64) -> Option<sql_types::IntegerType> {
    use sql_types::{IntegerType::*, IntegerWidth::*};

    Some(match physical_id {
        1 => Signed(Bits8),
        2 => Signed(Bits16),
        3 => Signed(Bits24),
        4 => Signed(Bits32),
        5 => Signed(Bits64),
        6 => Unsigned(Bits8),
        7 => Unsigned(Bits16),
        8 => Unsigned(Bits24),
        9 => Unsigned(Bits32),
        10 => Unsigned(Bits64),
        _ => return None,
    })
}
