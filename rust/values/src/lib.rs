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

//! Exact decimal arithmetic, SQL scalars, rows and data chunks.

mod data_chunk;
pub mod decimal;
mod record;
mod row;
mod scalar_value;
mod scalar_value_view;
mod temporal;

pub use arrow::field_coercibility;
pub use data_chunk::arrow;
pub use data_chunk::{
    DataChunk, DataChunkWriter, DecimalRef, DecimalView, I64Output, I64View, NumericOutput,
    NumericView, Vector, VectorWriter,
};
pub use decimal::{Decimal, DecimalError};
pub use record::RecordView;
pub use row::{Row, RowAccess, RowView};
pub use scalar_value::ScalarValue;
pub use scalar_value_view::{NullOrder, ScalarValueView, Truth};
pub use temporal::{Temporal, TemporalInputs, TimestampTimeZone, UNIX_TO_PG_DAYS, UNIX_TO_PG_MICROS};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    InvalidRow,
    MissingInput,
    TypeMismatch,
    FloatOutOfRange,
    InvalidTemporal,
    TemporalOutOfRange,
    MissingStatementTimestamp,
    UnexpectedTimeZoneTransition,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OverflowPolicy {
    Clamp,
    Error,
}
