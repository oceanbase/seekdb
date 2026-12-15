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

use crate::PhysicalType;
use charset::CharacterSet;

// The packed declaration caches the discriminant. Generate the reverse
// mapping from the same list so decoding never needs an unchecked cast.
macro_rules! value_kinds {
    ($($kind:ident,)+) => {
        /// Dispatch categories used by native scalar kernels. Several catalog
        /// types can share a category. Compare SQL declarations with LogicalType.
        #[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, serde::Serialize, serde::Deserialize)]
        #[repr(u8)]
        pub enum ValueKind { $($kind,)+ }

        impl ValueKind {
            pub(crate) const ALL: &[Self] = &[$(Self::$kind,)+];
        }
    };
}

value_kinds! {
    Null,
    I8,
    I16,
    I24,
    I32,
    I64,
    U8,
    U16,
    U24,
    U32,
    U64,
    Bit,
    Decimal,
    F32,
    F64,
    UnsignedF32,
    UnsignedF64,
    Date,
    DateTime,
    Time,
    Timestamp,
    Year,
    Char,
    Varchar,
    Binary,
    Varbinary,
    TinyText,
    Text,
    MediumText,
    LongText,
    TinyBlob,
    Blob,
    MediumBlob,
    LongBlob,
    Json,
    Geometry,
    Enum,
    Set,
    NamedEnum,
    Record,
    Opaque,
}

impl ValueKind {
    /// The physical layout, if the SQL kind alone determines it.
    /// DECIMAL returns None because its coefficient width depends on precision.
    #[inline]
    pub const fn physical_type(self) -> Option<PhysicalType> {
        use ValueKind::*;
        Some(match self {
            Null => PhysicalType::Null,
            I8 | I16 | I24 | I32 | I64 => PhysicalType::I64,
            U8 | U16 | U24 | U32 | U64 | Bit | Set => PhysicalType::U64,
            F32 | UnsignedF32 => PhysicalType::F32,
            F64 | UnsignedF64 => PhysicalType::F64,
            Decimal | Record | Opaque => return None,
            NamedEnum => PhysicalType::U32,
            // Native date offsets count days, times and timestamps use microseconds.
            Date => PhysicalType::I32,
            DateTime | Time | Timestamp => PhysicalType::I64,
            Year | Enum => PhysicalType::U16,
            Char | Varchar | TinyText | Text | MediumText | LongText | Binary | Varbinary
            | TinyBlob | Blob | MediumBlob | LongBlob | Json | Geometry => PhysicalType::Bytes,
        })
    }

    pub const fn is_text(self) -> bool {
        matches!(self, Self::Char | Self::Varchar) || self.is_text_lob()
    }

    pub const fn is_text_lob(self) -> bool {
        matches!(
            self,
            Self::TinyText | Self::Text | Self::MediumText | Self::LongText
        )
    }

    pub const fn is_blob(self) -> bool {
        matches!(
            self,
            Self::TinyBlob | Self::Blob | Self::MediumBlob | Self::LongBlob
        )
    }

    pub const fn lob_max_bytes(self) -> Option<u32> {
        Some(match self {
            Self::TinyText | Self::TinyBlob => (1 << 8) - 1,
            Self::Text | Self::Blob => (1 << 16) - 1,
            Self::MediumText | Self::MediumBlob => (1 << 24) - 1,
            Self::LongText | Self::LongBlob => (1 << 29) - 2,
            _ => return None,
        })
    }

    pub fn text_for_width(chars: u32, charset: CharacterSet) -> Result<Self, u32> {
        Self::lob_tier(
            chars,
            charset.max_bytes_per_char().into(),
            [Self::TinyText, Self::Text, Self::MediumText, Self::LongText],
        )
    }

    pub fn blob_for_width(bytes: u32) -> Result<Self, u32> {
        Self::lob_tier(
            bytes,
            1,
            [Self::TinyBlob, Self::Blob, Self::MediumBlob, Self::LongBlob],
        )
    }

    // Each declaration threshold includes one byte above the assignment limit.
    fn lob_tier(width: u32, unit: u32, tiers: [ValueKind; 4]) -> Result<Self, u32> {
        if width == 0 {
            return Ok(tiers[1]);
        }
        let limit = (tiers[3].lob_max_bytes().unwrap() + 1) / unit;
        tiers
            .into_iter()
            .find(|id| width <= (id.lob_max_bytes().unwrap() + 1) / unit)
            .ok_or(limit)
    }

    pub const fn blob_kind(self) -> Option<Self> {
        Some(match self {
            Self::TinyText | Self::TinyBlob => Self::TinyBlob,
            Self::Text | Self::Blob => Self::Blob,
            Self::MediumText | Self::MediumBlob => Self::MediumBlob,
            Self::LongText | Self::LongBlob => Self::LongBlob,
            _ => return None,
        })
    }

    pub const fn is_enum_or_set(self) -> bool {
        matches!(self, Self::Enum | Self::Set)
    }

    pub const fn is_numeric(self) -> bool {
        self.integer_kind().is_some()
            || matches!(
                self,
                Self::F32 | Self::F64 | Self::UnsignedF32 | Self::UnsignedF64 | Self::Decimal
            )
    }

    pub const fn is_signed_integer(self) -> bool {
        matches!(
            self,
            Self::I8 | Self::I16 | Self::I24 | Self::I32 | Self::I64
        )
    }

    pub const fn is_unsigned_integer(self) -> bool {
        matches!(
            self,
            Self::U8 | Self::U16 | Self::U24 | Self::U32 | Self::U64
        )
    }

    pub const fn integer_bits(self) -> Option<u8> {
        Some(match self {
            Self::I8 | Self::U8 => 8,
            Self::I16 | Self::U16 => 16,
            Self::I24 | Self::U24 => 24,
            Self::I32 | Self::U32 => 32,
            Self::I64 | Self::U64 => 64,
            _ => return None,
        })
    }

    pub const fn from_integer_bits(bits: u8, unsigned: bool) -> Option<Self> {
        Some(match (bits, unsigned) {
            (8, false) => Self::I8,
            (16, false) => Self::I16,
            (24, false) => Self::I24,
            (32, false) => Self::I32,
            (64, false) => Self::I64,
            (8, true) => Self::U8,
            (16, true) => Self::U16,
            (24, true) => Self::U24,
            (32, true) => Self::U32,
            (64, true) => Self::U64,
            _ => return None,
        })
    }

    pub const fn integer_bounds(self) -> Option<(i128, i128)> {
        let Some(bits) = self.integer_bits() else {
            return None;
        };
        let limit = 1_i128 << bits;
        Some(if self.is_signed_integer() {
            (-limit / 2, limit / 2 - 1)
        } else {
            (0, limit - 1)
        })
    }

    pub const fn integer_kind(self) -> Option<Self> {
        if self.integer_bits().is_some() {
            Some(self)
        } else {
            None
        }
    }
}
