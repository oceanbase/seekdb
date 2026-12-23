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
        NUMERIC_PG_LSN => (0, call.value(0)?),
        PG_LSN_PLI | PG_LSN_MII => (position(0)?, call.value(1)?),
        NUMERIC_PL_PG_LSN => (position(1)?, call.value(0)?),
        _ => return Err(FunctionError::InvalidProgram),
    };
    let offset = delta.as_decimal()?.ok_or(FunctionError::TypeMismatch)?;
    let report = |state, message: &str| {
        let mut error = sql_error::Diagnostic::error(state, message);
        if oid == NUMERIC_PL_PG_LSN {
            error.context = Some(r#"SQL function "numeric_pl_pg_lsn" statement 1"#.into());
        }
        FunctionError::Function(Box::new(error))
    };
    if !offset.is_finite() {
        let message = match (offset.is_nan(), oid) {
            (true, NUMERIC_PG_LSN) => "cannot convert NaN to pg_lsn",
            (true, PG_LSN_MII) => "cannot subtract NaN from pg_lsn",
            (true, _) => "cannot add NaN to pg_lsn",
            _ => "cannot convert infinity to pg_lsn",
        };
        return Err(report(sql_error::SqlState::FEATURE_NOT_SUPPORTED, message));
    }
    // Round the resulting location. Rounding a negative fractional offset
    // before adding it would move half-byte ties to the wrong side.
    let value = offset
        .round_shifted(base, oid == PG_LSN_MII)
        .and_then(|value| u64::try_from(value).ok())
        .ok_or_else(|| {
            report(
                if oid == NUMERIC_PG_LSN { sql_error::SqlState::INVALID_PARAMETER_VALUE }
                else { sql_error::SqlState::NUMERIC_VALUE_OUT_OF_RANGE },
                "pg_lsn out of range",
            )
        })?;
    Ok(ScalarValue::bigint(Lsn(value).packed()))
}
