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

use parser::LiteralKind;

pub use query::{BoundTemporalLiteral, TemporalKind, TemporalLiteralValue};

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
    Invalid,
    Unavailable,
    System(i32),
}

pub(crate) fn literal_kind(kind: LiteralKind, mysql_dates: bool) -> Option<TemporalKind> {
    Some(match kind {
        LiteralKind::Date if mysql_dates => TemporalKind::MysqlDate,
        LiteralKind::Date => TemporalKind::Date,
        LiteralKind::Time => TemporalKind::Time,
        LiteralKind::Timestamp if mysql_dates => TemporalKind::MysqlDateTime,
        LiteralKind::Timestamp => TemporalKind::DateTime,
        _ => return None,
    })
}
