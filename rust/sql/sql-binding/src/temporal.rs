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

use sql_parser::LiteralKind;

use crate::types::{ColumnType, ScalarType, BINARY_COLLATION};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum TemporalKind {
    Date,
    Time,
    DateTime,
    MysqlDate,
    MysqlDateTime,
}

impl TemporalKind {
    pub(crate) fn from_literal(kind: LiteralKind, mysql_dates: bool) -> Option<Self> {
        Some(match kind {
            LiteralKind::Date if mysql_dates => Self::MysqlDate,
            LiteralKind::Date => Self::Date,
            LiteralKind::Time => Self::Time,
            LiteralKind::Timestamp if mysql_dates => Self::MysqlDateTime,
            LiteralKind::Timestamp => Self::DateTime,
            _ => return None,
        })
    }
}

pub enum TemporalValue {
    Valid { value: i64, scale: i16 },
    Invalid,
}

/// Converts wall-clock SQL literals using the mode of the current statement.
pub trait TemporalConverter {
    fn convert(&self, kind: TemporalKind, text: &[u8]) -> Result<TemporalValue, TemporalConversionError>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TemporalConversionError {
    Unavailable,
    System(i32),
}

#[derive(Clone, PartialEq)]
pub enum TemporalLiteralValue {
    Encoded(i64),
    ZeroDate,
    Invalid(Box<[u8]>),
}

#[derive(Clone, PartialEq)]
pub struct BoundTemporalLiteral {
    pub kind: TemporalKind,
    pub value: TemporalLiteralValue,
    pub scale: i16,
}

impl BoundTemporalLiteral {
    pub(crate) fn zero_date(scalar: ScalarType) -> Option<Self> {
        let kind = match scalar {
            ScalarType::Date => TemporalKind::Date,
            ScalarType::DateTime => TemporalKind::DateTime,
            ScalarType::MysqlDate => TemporalKind::MysqlDate,
            ScalarType::MysqlDateTime => TemporalKind::MysqlDateTime,
            _ => return None,
        };
        Some(Self { kind, value: TemporalLiteralValue::ZeroDate, scale: 0 })
    }

    pub(crate) fn string_length(&self) -> i32 {
        let length = match self.kind {
            TemporalKind::Date | TemporalKind::MysqlDate => return 10,
            TemporalKind::DateTime | TemporalKind::MysqlDateTime => 19,
            TemporalKind::Time => {
                let value = match self.value { TemporalLiteralValue::Encoded(value) => value, _ => 0 };
                let extra_hour_digit = value.unsigned_abs() >= 100 * 60 * 60 * 1_000_000;
                8 + i32::from(value < 0) + i32::from(extra_hour_digit)
            }
        };
        length + i32::from(self.scale) + i32::from(self.scale > 0)
    }

    pub(crate) fn ty(&self) -> ColumnType {
        ColumnType {
            scalar: match self.kind {
                TemporalKind::Date => ScalarType::Date,
                TemporalKind::Time => ScalarType::Time,
                TemporalKind::DateTime => ScalarType::DateTime,
                TemporalKind::MysqlDate => ScalarType::MysqlDate,
                TemporalKind::MysqlDateTime => ScalarType::MysqlDateTime,
            },
            nullable: false,
            precision: -1,
            scale: self.scale,
            length: -1,
            length_in_characters: false,
            collation: BINARY_COLLATION,
        }
    }
}
