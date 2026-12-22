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

//! Exact decimal arithmetic, SQL scalars and rows.

pub mod decimal;
pub mod order_key;
pub mod record;
mod temporal;
pub use temporal::{
    CalendarDate, CalendarDateTime, DateRepresentation, FractionalSecondsMode, Temporal,
    TemporalInputs, TimestampTimeZone,
};

mod row;
mod scalar_value;
mod scalar_value_view;

pub use decimal::{Decimal, DecimalError};
pub use row::{Row, RowAccess};
pub use scalar_value::ScalarValue;
pub use scalar_value_view::{NullOrder, ScalarValueView, Truth};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    InvalidRow,
    MissingInput,
    TypeMismatch,
    FloatOutOfRange,
    InvalidTemporal,
    MissingStatementTimestamp,
    UnexpectedTimeZoneTransition,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OverflowPolicy {
    Clamp,
    Error,
}

/// PostgreSQL's internal "char" accepts a three-digit octal escape or
/// the first byte of the input, even when that splits a UTF-8 character.
pub fn parse_postgres_char(input: &[u8]) -> u8 {
    match input {
        [b'\\', high, middle, low] if input[1..].iter().all(|digit| matches!(digit, b'0'..=b'7')) => {
            ((high - b'0') << 6) | ((middle - b'0') << 3) | (low - b'0')
        }
        [first, ..] => *first,
        [] => 0,
    }
}

pub fn write_postgres_char(out: &mut impl std::fmt::Write, byte: u8) -> std::fmt::Result {
    match byte {
        0 => Ok(()),
        1..=127 => out.write_char(char::from(byte)),
        _ => write!(out, "\\{byte:03o}"),
    }
}

/// PostgreSQL uses fixed notation for exponents in [-4, 6) for float4
/// and [-4, 15) for float8. Compare against the lower bound in the
/// original precision so that 0.0001::real stays in fixed notation.
pub fn write_postgres_float<T>(out: &mut impl std::fmt::Write, number: T) -> std::fmt::Result
where
    T: std::fmt::Display + std::fmt::LowerExp + Into<f64> + Copy,
{
    let value = number.into();
    let fixed = if std::mem::size_of::<T>() == 4 {
        f64::from(1e-4_f32)..1e6
    } else {
        1e-4..1e15
    };
    if value.is_infinite() {
        return out.write_str(if value.is_sign_negative() { "-Infinity" } else { "Infinity" });
    }
    if value == 0.0 || value.is_nan() || fixed.contains(&value.abs()) {
        return write!(out, "{number}");
    }
    let scientific = format!("{number:e}");
    let (mantissa, exponent) = scientific.split_once('e').ok_or(std::fmt::Error)?;
    let exponent = exponent.parse::<i32>().map_err(|_| std::fmt::Error)?;
    write!(out, "{mantissa}e{exponent:+03}")
}
