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

//! Text result metadata and row encoding for the MySQL transport.

use sql_types::{IntegerType, SqlType};
use crate::native_bridge::ffi::NativeColumnType;
use super::QueryError;

pub(crate) fn wire_type(ty: SqlType) -> Result<(NativeColumnType, u32, bool), QueryError> {
    Ok(match ty {
        SqlType::Null => (NativeColumnType::Other, 0, false),
        SqlType::Integer(ty) => {
            let (width, unsigned) = match ty {
                IntegerType::Signed(width) => (width, false),
                IntegerType::Unsigned(width) => (width, true),
            };
            let (kind, size) = NativeColumnType::signed_column(width);
            (kind, size, unsigned)
        }
        SqlType::Varchar(ty) => (NativeColumnType::Utf8mb4GeneralCi, ty.max_chars.saturating_mul(4), false),
        SqlType::Varbinary(ty) => (NativeColumnType::Varbinary, ty.max_bytes, false),
        _ => return Err(QueryError::Unsupported),
    })
}
