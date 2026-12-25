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

//! Range values retain their type OID alongside canonical PostgreSQL text.
//! Decode finite bounds with the subtype input function.

use sql_types::Oid;
use values::ScalarValue;

pub(super) fn bound(input: &str, upper: bool, subtype: Oid) -> error::Result<ScalarValue> {
    if input == "empty" {
        return Ok(ScalarValue::NULL);
    }
    let [b'[' | b'(', body @ .., b']' | b')'] = input.as_bytes() else {
        return Err(sql_error::invalid_row());
    };
    let fields =
        sql_types::postgres::record::parse_fields(body).map_err(|_| sql_error::invalid_row())?;
    let [lower, higher] = <[_; 2]>::try_from(fields).map_err(|_| sql_error::invalid_row())?;
    let Some(bytes) = (if upper { higher } else { lower }) else {
        return Ok(ScalarValue::NULL);
    };
    Ok(physical_expr::postgres_input(
        std::str::from_utf8(&bytes)?.into(),
        subtype,
        -1,
    )?)
}
