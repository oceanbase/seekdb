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

use super::extended::{interval, shift_timestamp};
use crate::{FunctionCall, FunctionError};
use sql_error::{Diagnostic, SqlState};
use std::time::Duration;
use values::ScalarValue;

fn range_error(message: &str, detail: &str) -> FunctionError {
    let mut report = Diagnostic::error(SqlState::DATETIME_FIELD_OVERFLOW, message.to_owned());
    report.detail = Some(detail.to_owned());
    FunctionError::Function(Box::new(report))
}

fn timestamp_range() -> FunctionError {
    range_error(
        "timestamp out of range for UUID version 7",
        "UUID version 7 supports timestamps from 1970-01-01 to approximately year 10889.",
    )
}

pub(crate) fn uuid_v7(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    let now = uuid_generator::v7_timestamp().map_err(|_| timestamp_range())?;
    let timestamp = if call.arguments().is_empty() {
        now
    } else {
        if interval::infinity(&interval::parse(&call.text(0)?)?).is_some() {
            return Err(range_error(
                "interval out of range for UUID version 7",
                "UUID version 7 does not support infinite intervals.",
            ));
        }
        let micros = i64::try_from(now.as_micros()).map_err(|_| timestamp_range())?;
        let shifted = shift_timestamp(
            &ScalarValue::bigint(micros - sql_types::postgres::timestamp::UNIX_OFFSET),
            call.value(0)?,
            false,
            call.context().services.time_zone(),
        )?;
        let shifted = shifted.as_i64()?.ok_or(FunctionError::TypeMismatch)?;
        let micros = u64::try_from(shifted.checked_add(sql_types::postgres::timestamp::UNIX_OFFSET).ok_or_else(timestamp_range)?).map_err(|_| timestamp_range())?;
        Duration::from_micros(micros) + Duration::from_nanos(u64::from(now.subsec_nanos() % 1000))
    };
    let id = uuid_generator::generate_v7(timestamp).map_err(|e| match e {
        uuid_generator::Error::Clock => timestamp_range(),
        uuid_generator::Error::Entropy => FunctionError::RandomSourceUnavailable,
    })?;
    Ok(ScalarValue::from_bytes(call.return_type(), id.as_bytes())?)
}

fn bytes<'a>(call: &FunctionCall<'a>) -> Result<&'a [u8; 16], FunctionError> {
    call.value(0)?
        .as_bytes()?
        .ok_or(FunctionError::TypeMismatch)?
        .try_into()
        .map_err(|_| FunctionError::TypeMismatch)
}

fn version(b: &[u8; 16]) -> Option<u8> {
    (b[8] & 0xc0 == 0x80).then_some(b[6] >> 4)
}

pub(crate) fn uuid_version(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    Ok(version(bytes(call)?).map_or(ScalarValue::NULL, |n| ScalarValue::bigint(i64::from(n))))
}

pub(crate) fn uuid_timestamp(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    let b = bytes(call)?;
    let micros = match version(b) {
        Some(1) => {
            // UUIDv1 stores 100 ns ticks since 1582-10-15 in low, mid, high order.
            let ticks = i64::from_be_bytes([b[6] & 0x0f, b[7], b[4], b[5], b[0], b[1], b[2], b[3]]);
            ticks / 10 - 12_219_292_800_000_000
        }
        Some(7) => i64::from_be_bytes([0, 0, b[0], b[1], b[2], b[3], b[4], b[5]]) * 1000,
        _ => return Ok(ScalarValue::NULL),
    };
    Ok(ScalarValue::bigint(micros - sql_types::postgres::timestamp::UNIX_OFFSET))
}
