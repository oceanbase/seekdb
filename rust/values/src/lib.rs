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
pub mod text_output;
pub mod record;
mod temporal;
pub use temporal::{
    CalendarDate, CalendarDateTime, DateRepresentation, FractionalSecondsMode, Temporal,
    TemporalInputs, TimestampTimeZone,
};

mod key;
pub use key::{IndexEndpoint,HeapFetch, TupleSearch, KeyArgument, PrimaryKeyOperand, PrimaryKeySelection};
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
