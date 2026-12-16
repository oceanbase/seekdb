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
pub mod expression;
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

#[cfg(test)]
mod lob_tests {
    use super::*;
    #[test]
    fn unit_width_is_distinct_from_payload_capacity() {
        let text = SqlType::varchar(4, charset::TextCollation::C);
        let binary = SqlType::varbinary(4);
        assert_eq!((text.max_bytes_per_unit(), text.max_bytes()), (Some(4), Some(16)));
        assert_eq!((binary.max_bytes_per_unit(), binary.max_bytes()), (Some(1), Some(4)));
        assert_eq!(SqlType::NULL.max_bytes_per_unit(), None);
        assert_eq!(SqlType::varchar(u32::MAX, charset::TextCollation::C).max_bytes(), None);
    }

    #[test]
    fn width_thresholds_include_one_byte_above_the_assignment_limit() {
        use LobSize::*;
        for (width, binary, id) in [
            (0, true, Normal),
            (256, true, Tiny),
            (257, true, Normal),
            (65_536, true, Normal),
            (65_537, true, Medium),
            (0, false, Normal),
            (64, false, Tiny),
            (65, false, Normal),
            (16_384, false, Normal),
            (16_385, false, Medium),
            (4_194_304, false, Medium),
            (4_194_305, false, Long),
            (134_217_727, false, Long),
        ] {
            let tier = if binary {
                LobSize::blob_for_width(width)
            } else {
                LobSize::text_for_width(width, charset::CharacterSet::Utf8mb4)
            };
            assert_eq!(tier, Ok(id));
        }
        assert_eq!(
            LobSize::text_for_width(134_217_728, charset::CharacterSet::Utf8mb4),
            Err(134_217_727)
        );
        assert_eq!(LobSize::blob_for_width(u32::MAX), Err(536_870_911));
    }
}
