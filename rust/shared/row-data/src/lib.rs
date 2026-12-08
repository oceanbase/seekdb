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

mod row;
mod temporal;
mod value;

pub use row::{ColumnDesc, OwnedRow, Row, RowLayout};
pub use temporal::{
    CalendarDate, CalendarDateTime, DateRepresentation, FractionalSecondsMode, Temporal,
    TemporalContext, TimestampTimeZone,
};
pub use value::{EnumSetInner, NullOrder, Truth, Value, ValueRef};

/// Encodes one projected row incrementally so callers can apply a size limit.
pub trait RowEncoder {
    type Output;
    type Error;

    fn encode(
        &mut self,
        layout: &RowLayout,
        values: impl Iterator<Item = Result<Value, Self::Error>>,
    ) -> Result<Self::Output, Self::Error>;
}

use sql_types::SqlType;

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
