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
pub mod declaration;
mod charset;
pub use charset::{CharacterSet, TextCollation};
pub mod collation;
pub mod expression;
pub mod query;
mod ddl_history;

pub use ddl_history::is_table_ddl_operation;
pub use logical_type::DecimalDeclarationError;
use std::num::NonZeroU32;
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

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct TextType {
    pub collation: TextCollation,
    pub coercibility: CollationCoercibility,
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

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EnumSetKind {
    Enum,
    Set,
}

/// Resolved labels in declaration order. Ordinals and masks are relative to
/// this definition. Cloning shares the labels with compiled expressions.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EnumSetType {
    kind: EnumSetKind,
    labels: Arc<[Arc<[u8]>]>,
    collation: TextCollation,
}

impl EnumSetType {
    pub fn new(kind: EnumSetKind, labels: Vec<Arc<[u8]>>, collation: TextCollation) -> Option<Self> {
        let limit = match kind {
            EnumSetKind::Enum => usize::from(u16::MAX),
            EnumSetKind::Set => u64::BITS as usize,
        };
        if labels.is_empty() || labels.len() > limit {
            return None;
        }
        Some(Self { kind, labels: labels.into(), collation })
    }

    pub fn kind(&self) -> EnumSetKind {
        self.kind
    }

    pub fn labels(&self) -> &[Arc<[u8]>] {
        &self.labels
    }

    pub fn collation(&self) -> TextCollation {
        self.collation
    }
}

#[cfg(test)]
mod enum_set_tests {
    use super::*;

    #[test]
    fn enum_set_definition_includes_order_kind_and_collation() {
        let a = Arc::<[u8]>::from(b"a".as_slice());
        let b = Arc::<[u8]>::from(b"b".as_slice());
        let en = |labels, collation| EnumSetType::new(EnumSetKind::Enum, labels, collation).unwrap();
        let ci = TextCollation::Utf8mb4GeneralCi;
        let original = en(vec![a.clone(), b.clone()], ci);
        assert_eq!(original, original.clone());
        assert_ne!(original, en(vec![b.clone(), a.clone()], ci));
        assert_ne!(original, en(vec![a.clone(), b.clone()], TextCollation::Utf8mb4Bin));
        assert_ne!(original, EnumSetType::new(EnumSetKind::Set, vec![a, b], ci).unwrap());
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CharacterType {
    pub max_chars: u32,
    pub text: TextType,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LobKind {
    Tiny,
    Regular,
    Medium,
    Long,
}

impl LobKind {
    /// Select the storage tier for TEXT(M) or BLOB(M). The declaration
    /// thresholds include one byte beyond each tier's assignment limit.
    pub fn from_regular_width(width: u32, bytes_per_unit: NonZeroU32) -> Result<Self, u32> {
        if width == 0 {
            return Ok(Self::Regular);
        }
        let unit = bytes_per_unit.get();
        let limit = (Self::Long.max_bytes() + 1) / unit;
        if width > limit {
            return Err(limit);
        }
        let bytes = width * unit;
        Ok([Self::Tiny, Self::Regular, Self::Medium]
            .into_iter()
            .find(|kind| bytes <= kind.max_bytes() + 1)
            .unwrap_or(Self::Long))
    }

    pub const fn max_bytes(self) -> u32 {
        match self {
            Self::Tiny => (1 << 8) - 1,
            Self::Regular => (1 << 16) - 1,
            Self::Medium => (1 << 24) - 1,
            Self::Long => (1 << 29) - 2,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TextLobType {
    pub kind: LobKind,
    pub text: TextType,
}

#[cfg(test)]
mod lob_tests {
    use super::*;

    #[test]
    fn regular_lob_width_uses_declaration_thresholds() {
        let binary = NonZeroU32::new(1).unwrap();
        let utf8mb4 = NonZeroU32::new(4).unwrap();
        assert_eq!(LobKind::from_regular_width(0, binary), Ok(LobKind::Regular));
        for (width, unit, kind) in [
            (256, binary, LobKind::Tiny),
            (257, binary, LobKind::Regular),
            (64, utf8mb4, LobKind::Tiny),
            (65, utf8mb4, LobKind::Regular),
            (16_384, utf8mb4, LobKind::Regular),
            (16_385, utf8mb4, LobKind::Medium),
            (4_194_304, utf8mb4, LobKind::Medium),
            (4_194_305, utf8mb4, LobKind::Long),
            (134_217_727, utf8mb4, LobKind::Long),
        ] {
            assert_eq!(LobKind::from_regular_width(width, unit), Ok(kind));
        }
        assert_eq!(LobKind::from_regular_width(134_217_728, utf8mb4), Err(134_217_727));
        assert_eq!(LobKind::from_regular_width(u32::MAX, binary), Err(536_870_911));
    }
}

impl CharacterType {
    pub const MAX_BYTES: usize = 1024 * 1024;
    pub const MAX_CHAR_WIDTH: u32 = 256;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BinaryStringType {
    pub max_bytes: u32,
    pub coercibility: CollationCoercibility,
}

impl BinaryStringType {
    pub const MAX_VARBINARY_BYTES: u32 = 65_535;
}

impl TextType {
    pub const fn utf8mb4(collation: TextCollation, coercibility: CollationCoercibility) -> Self {
        Self {
            collation,
            coercibility,
        }
    }

    /// Merge supported collations of the same character set. A comparison
    /// with conflicting equal-strength nonbinary collations needs SQL diagnostics.
    pub fn merge_utf8mb4(self, other: Self) -> Option<Self> {
        use CollationCoercibility::{Explicit, Invalid};
        use TextCollation::Utf8mb4Bin;
        let (left, right) = (self.collation, other.collation);
        if self.coercibility == Invalid || other.coercibility == Invalid {
            return None;
        }
        if self.coercibility < other.coercibility {
            return Some(self);
        }
        if other.coercibility < self.coercibility {
            return Some(other);
        }
        if left == right {
            return Some(self);
        }
        if self.coercibility == Explicit {
            return None;
        }
        match (left, right) {
            (Utf8mb4Bin, _) => Some(self),
            (_, Utf8mb4Bin) => Some(other),
            _ => None,
        }
    }
}
