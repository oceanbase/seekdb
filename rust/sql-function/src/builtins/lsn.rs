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

use crate::{FunctionCall, FunctionError};
use sql_types::postgres::{Lsn, builtins::procedure::*};
use values::{Decimal, ScalarValue};

pub(crate) fn lsn_arithmetic(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    let position = |i| {
        call.value(i)?
            .as_i64()?
            .map(|id| i128::from(Lsn::unpack(id).0))
            .ok_or(FunctionError::TypeMismatch)
    };
    let oid = call.info.description.function_oid;
    if oid == PG_LSN_MI {
        let difference = position(0)? - position(1)?;
        return Ok(ScalarValue::decimal(Decimal::from_integer(difference))?);
    }
    let (base, delta) = match oid {
        PG_LSN_PLI | PG_LSN_MII => (position(0)?, call.value(1)?),
        NUMERIC_PL_PG_LSN => (position(1)?, call.value(0)?),
        _ => return Err(FunctionError::InvalidProgram),
    };
    let offset = delta.as_decimal()?.ok_or(FunctionError::TypeMismatch)?;
    // Round the resulting location. Rounding a negative fractional offset
    // before adding it would move half-byte ties to the wrong side.
    let value = offset
        .round_shifted(base, oid == PG_LSN_MII)
        .and_then(|value| u64::try_from(value).ok())
        .ok_or_else(|| super::cast::range_error("pg_lsn"))?;
    Ok(ScalarValue::bigint(Lsn(value).packed()))
}
