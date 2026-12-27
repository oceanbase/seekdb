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

//! SQL type declarations and their physical layouts.

pub mod cast;
mod ddl_history;
pub mod declaration;
mod sql_type;
pub mod postgres;
pub mod query;
mod schema;
mod width;

pub use ddl_history::is_table_ddl_operation;
pub use declaration::FloatingDeclarationError;
pub use sql_type::{
    DecimalDeclarationError, EnumMembers, SqlType, NumericSpec, TypeInfo,
};
pub use postgres::Oid;
pub use schema::{ColumnDesc, RowLayout};
pub use width::{IntegerWidth, LobSize};

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, serde::Serialize, serde::Deserialize)]
#[serde(try_from = "u8")]
pub struct FractionalSecondsPrecision(u8);

impl TryFrom<u8> for FractionalSecondsPrecision {
    type Error = &'static str;

    fn try_from(digits: u8) -> Result<Self, Self::Error> {
        Self::new(digits.into()).ok_or("invalid fractional seconds precision")
    }
}

impl FractionalSecondsPrecision {
    pub const MAX: u8 = 6;

    pub fn new(digits: u64) -> Option<Self> {
        (digits <= u64::from(Self::MAX)).then_some(Self(digits as u8))
    }

    pub const fn digits(self) -> u8 {
        self.0
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TemporalType {
    Date,
    DateTime(FractionalSecondsPrecision),
    Time(FractionalSecondsPrecision),
    Timestamp(FractionalSecondsPrecision),
    Year,
}

/// The input to temporal declaration validation before precision has been checked.
pub enum TemporalDeclaration {
    Date,
    DateTime(u64),
    Time(u64),
    Timestamp(u64),
    Year,
}

impl TemporalDeclaration {
    pub fn bind(self) -> Result<TemporalType, u64> {
        let (precision, make): (u64, fn(FractionalSecondsPrecision) -> TemporalType) = match self {
            Self::Date => return Ok(TemporalType::Date),
            Self::Year => return Ok(TemporalType::Year),
            Self::DateTime(precision) => (precision, TemporalType::DateTime),
            Self::Time(precision) => (precision, TemporalType::Time),
            Self::Timestamp(precision) => (precision, TemporalType::Timestamp),
        };
        FractionalSecondsPrecision::new(precision).map(make).ok_or(precision)
    }
}

impl TemporalType {
    pub fn same_kind(self, other: Self) -> bool {
        std::mem::discriminant(&self) == std::mem::discriminant(&other)
    }

    pub fn converts_from_without_context(self, source: Self) -> bool {
        use TemporalType::*;
        self.same_kind(source)
            || matches!((source, self), (Date, DateTime(_) | Time(_)) | (DateTime(_), Date | Time(_)))
    }

    pub fn converts_using_time_zone(self, source: Self) -> bool {
        use TemporalType::*;
        matches!((source, self), (Timestamp(_), Date | DateTime(_) | Time(_)) | (Date | DateTime(_), Timestamp(_)))
    }

    pub fn converts_using_statement_date(self, source: Self) -> bool {
        matches!((source, self), (Self::Time(_), Self::Date | Self::DateTime(_) | Self::Timestamp(_)))
    }

    pub fn common_choice_type(self, other: Self) -> Option<Self> {
        use TemporalType::*;
        Some(match (self, other) {
            (Date, Date) => Date,
            (Year, Year) => Year,
            (DateTime(left), DateTime(right)) => DateTime(left.max(right)),
            (Time(left), Time(right)) => Time(left.max(right)),
            (Timestamp(left), Timestamp(right)) => Timestamp(left.max(right)),
            (Date, DateTime(precision) | Timestamp(precision))
            | (DateTime(precision) | Timestamp(precision), Date) => DateTime(precision),
            (DateTime(left), Timestamp(right)) | (Timestamp(right), DateTime(left)) => {
                DateTime(left.max(right))
            }
            _ => return None,
        })
    }

    pub const fn fractional_seconds(self) -> Option<FractionalSecondsPrecision> {
        match self {
            Self::Date | Self::Year => None,
            Self::DateTime(precision) | Self::Time(precision) | Self::Timestamp(precision) => {
                Some(precision)
            }
        }
    }
}
