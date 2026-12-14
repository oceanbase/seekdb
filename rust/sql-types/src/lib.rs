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

//! Logical SQL types shared by binders and scalar execution.

pub mod cast;
pub mod column;
pub use column::{ColumnDesc, ColumnWidth};
pub mod declaration;
mod charset;
pub use charset::{CharacterSet, TextCollation};
pub mod collation;
pub mod expression;
pub mod query;
mod ddl_history;

pub use ddl_history::is_table_ddl_operation;
pub use logical_type::DecimalDeclarationError;
#[cfg(test)]
use std::sync::Arc;

mod logical_type;
pub use logical_type::{LogicalType, LogicalTypeId};
pub use physical_types::PhysicalType;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FloatingDeclarationError {
    BinaryPrecision,
    DisplayWidth,
    ScaleTooLarge,
    ScaleExceedsPrecision,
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
    pub fn bind(self) -> Result<LogicalType, u64> {
        match self {
            Self::Date => Ok(LogicalType::DATE),
            Self::Year => Ok(LogicalType::YEAR),
            Self::DateTime(p) => LogicalType::datetime(p).ok_or(p),
            Self::Time(p) => LogicalType::time(p).ok_or(p),
            Self::Timestamp(p) => LogicalType::timestamp(p).ok_or(p),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Hash)]
#[repr(u8)]
pub enum CollationCoercibility {
    Explicit = 0,
    None = 1,
    Implicit = 2,
    SystemConstant = 3,
    Coercible = 4,
    Numeric = 5,
    Ignorable = 6,
    Invalid = 7,
}

impl TryFrom<u8> for CollationCoercibility {
    type Error = ();

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        Ok(match value {
            0 => Self::Explicit,
            1 => Self::None,
            2 => Self::Implicit,
            3 => Self::SystemConstant,
            4 => Self::Coercible,
            5 => Self::Numeric,
            6 => Self::Ignorable,
            7 => Self::Invalid,
            _ => return Err(()),
        })
    }
}

#[cfg(test)]
mod enum_set_tests {
    use super::*;

    #[test]
    fn enum_set_definition_includes_order_kind_and_collation() {
        let a = Arc::<[u8]>::from(b"a".as_slice());
        let b = Arc::<[u8]>::from(b"b".as_slice());
        let en = |labels, collation| LogicalType::enumeration(labels, collation).unwrap();
        let ci = TextCollation::Utf8mb4GeneralCi;
        let original = en(vec![a.clone(), b.clone()], ci);
        assert_eq!(original, original.clone());
        assert_ne!(original, en(vec![b.clone(), a.clone()], ci));
        assert_ne!(
            original,
            en(vec![a.clone(), b.clone()], TextCollation::Utf8mb4Bin)
        );
        assert_ne!(original, LogicalType::set(vec![a, b], ci).unwrap());
    }
}

#[cfg(test)]
mod lob_tests {
    use super::*;
    #[test]
    fn width_thresholds_include_one_byte_above_the_assignment_limit() {
        use LogicalTypeId::*;
        for (width, binary, id) in [
            (0, true, Blob),
            (256, true, TinyBlob),
            (257, true, Blob),
            (65_536, true, Blob),
            (65_537, true, MediumBlob),
            (0, false, Text),
            (64, false, TinyText),
            (65, false, Text),
            (16_384, false, Text),
            (16_385, false, MediumText),
            (4_194_304, false, MediumText),
            (4_194_305, false, LongText),
            (134_217_727, false, LongText),
        ] {
            assert_eq!(LogicalTypeId::lob_for_width(width, binary), Ok(id));
        }
        assert_eq!(
            LogicalTypeId::lob_for_width(134_217_728, false),
            Err(134_217_727)
        );
        assert_eq!(
            LogicalTypeId::lob_for_width(u32::MAX, true),
            Err(536_870_911)
        );
    }
}
