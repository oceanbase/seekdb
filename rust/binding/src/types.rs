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

//! Binding rules for computed declarations. Width and nullability remain
//! properties of the source expression or output column.
use ::sql_types::{Oid, SqlType};
pub use ::sql_types::ColumnDesc;
pub use catalog_types::{integer_display_precision, ColumnWidth};

pub(crate) const NATIONAL_CHARSET: charset::CharacterSet = charset::CharacterSet::Utf8mb4;

pub(crate) fn number(base: SqlType, precision: i16, scale: i16) -> Option<SqlType> {
    if base.is_decimal() && scale == -1 {
        Some(Oid::NUMERIC.sql_type())
    } else if base.is_decimal() {
        SqlType::decimal(precision.try_into().ok()?, scale.try_into().ok()?).ok()
    } else {
        (base.is_integer() || base.is_floating()).then_some(base)
    }
}
