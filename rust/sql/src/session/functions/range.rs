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

use super::text_arg;
use sql_error::{Diagnostic, SqlState};
use sql_types::Oid;
use values::ScalarValue;

pub(super) fn construct(
    oid: Oid,
    subtype: Oid,
    args: &[ScalarValue],
) -> error::Result<ScalarValue> {
    let [lower, upper, flags @ ..] = args else {
        return Err(sql_error::invalid_row());
    };
    let flags = match flags {
        [] => "[)",
        [value] if value.is_null() => {
            return Err(Diagnostic::error(
                SqlState::DATA_EXCEPTION,
                "range constructor flags argument must not be null",
            )
            .into());
        }
        [value] => text_arg(value)?,
        _ => return Err(sql_error::invalid_row()),
    };
    let ty = subtype
        .as_builtin()
        .ok_or_else(sql_error::unsupported)?
        .sql_type();
    Ok(
        sql_function::conversion::construct_range(oid, &ty, lower, upper, flags.as_bytes())
            .map_err(physical_expr::Error::from)?,
    )
}

pub(super) fn bound(input: &str, upper: bool, subtype: Oid) -> error::Result<ScalarValue> {
    let Some(range) =
        sql_types::postgres::RangeLiteral::parse(input).map_err(|_| sql_error::invalid_row())?
    else {
        return Ok(ScalarValue::NULL);
    };
    let Some(bytes) = (if upper { range.upper } else { range.lower }) else {
        return Ok(ScalarValue::NULL);
    };
    Ok(physical_expr::postgres_input(
        charset::decode_utf8(&bytes)
            .map_err(|_| sql_error::invalid_row())?
            .into(),
        subtype,
        -1,
    )?)
}
