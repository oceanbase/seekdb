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

pub mod array;
pub mod decimal;
pub mod order_key;
pub mod postgres_text;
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
pub use scalar_value_view::{ByteStorage, NullOrder, ScalarValueView, Truth};

/// PostgreSQL equality merges both signed zeros and all NaN payloads.
/// Widen real values before comparison with double precision.
pub fn float_key(value: f64) -> i64 {
    if value == 0.0 { 0 }
    else if value.is_nan() { f64::NAN.to_bits() as i64 }
    else { value.to_bits() as i64 }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    DatumVersionMismatch,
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
    write!(out, "{}", sql_types::postgres::FloatText(number))
}
