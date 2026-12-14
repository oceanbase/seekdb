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

//! Shared typed values, borrowed rows and owned row images.

mod batch;
mod row;
mod temporal;
mod typed_value;
mod value;

pub use batch::arrow::field_coercibility;
pub use batch::{
    ColumnarBatch, ColumnarBatchWriter, DecimalRef, DecimalView, I64Output, I64View, NumericOutput,
    NumericView, Vector, VectorWriter,
};
pub use row::{ColumnDesc, Row, RowAccess, RowLayout, RowView};
pub use temporal::{
    CalendarDate, CalendarDateTime, DateRepresentation, FractionalSecondsMode, Temporal,
    TemporalInputs, TimestampTimeZone,
};
pub use typed_value::{BinaryKind, TextKind, TypedValue};
pub use value::{NullOrder, ScalarView, Truth};

use sql_types::LogicalType;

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
