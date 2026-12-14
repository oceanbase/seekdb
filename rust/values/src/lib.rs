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

//! Exact decimal arithmetic and, with runtime, SQL scalars, rows and columnar batches.
pub mod decimal;
pub use decimal::{Decimal, DecimalDisplay, DecimalError};

#[cfg(feature = "runtime")]
mod batch;
#[cfg(feature = "runtime")]
mod row;
#[cfg(feature = "runtime")]
mod temporal;
#[cfg(feature = "runtime")]
mod scalar_value;
#[cfg(feature = "runtime")]
mod scalar_value_view;

#[cfg(feature = "runtime")]
pub use batch::arrow;
#[cfg(feature = "runtime")]
pub use arrow::field_coercibility;
#[cfg(feature = "runtime")]
pub use batch::{
    ColumnarBatch, ColumnarBatchWriter, DecimalRef, DecimalView, I64Output, I64View, NumericOutput,
    NumericView, Vector, VectorWriter,
};
#[cfg(feature = "runtime")]
pub use row::{Row, RowAccess, RowView};
#[cfg(feature = "runtime")]
pub use temporal::{
    CalendarDate, CalendarDateTime, DateRepresentation, FractionalSecondsMode, Temporal,
    TemporalInputs, TimestampTimeZone,
};
#[cfg(feature = "runtime")]
pub use scalar_value::{BinaryKind, TextKind, ScalarValue};
#[cfg(feature = "runtime")]
pub use scalar_value_view::{NullOrder, ScalarValueView, Truth};

#[cfg(feature = "runtime")]
use types::LogicalType;

#[cfg(feature = "runtime")]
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

#[cfg(feature = "runtime")]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OverflowPolicy {
    Clamp,
    Error,
}
