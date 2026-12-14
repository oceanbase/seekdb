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

pub use crate::bound::{BoundTemporalLiteral, TemporalKind};

pub struct TemporalValue {
    pub value: i64,
    pub scale: u8,
}

/// Convert a literal to a validated PG-epoch value with its declared precision.
pub trait TemporalConverter {
    fn convert(
        &self,
        kind: TemporalKind,
        text: &[u8],
    ) -> Result<TemporalValue, TemporalConversionError>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TemporalConversionError {
    Unavailable,
    InvalidFormat,
    OutOfRange,
    System(i32),
}

pub(crate) fn literal_kind(kind: LiteralKind) -> Option<TemporalKind> {
    Some(match kind {
        LiteralKind::Date => TemporalKind::Date,
        LiteralKind::Time => TemporalKind::Time,
        LiteralKind::Timestamp => TemporalKind::DateTime,
        _ => return None,
    })
}
