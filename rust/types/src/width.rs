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

use charset::CharacterSet;

/// Integer limits belong to the SQL declaration, independently of the
/// widened representation used during evaluation.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, serde::Serialize, serde::Deserialize)]
pub enum IntegerWidth {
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
}

impl IntegerWidth {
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

    pub const fn bits(self) -> u8 {
        match self {
            Self::I8 | Self::U8 => 8,
            Self::I16 | Self::U16 => 16,
            Self::I24 | Self::U24 => 24,
            Self::I32 | Self::U32 => 32,
            Self::I64 | Self::U64 => 64,
        }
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

    pub const fn bounds(self) -> (i128, i128) {
        let bits = self.bits();
        let limit = 1_i128 << bits;
        if self.is_signed_integer() {
            (-limit / 2, limit / 2 - 1)
        } else {
            (0, limit - 1)
        }
    }
}

/// Capacity of a native TEXT or BLOB declaration. Q3 stores the tier
/// inside TEXT using its historical spelling. BLOB has its own Q3 tags.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, serde::Serialize, serde::Deserialize)]
pub enum LobSize {
    #[serde(rename = "TinyText")]
    Tiny,
    #[serde(rename = "Text")]
    Normal,
    #[serde(rename = "MediumText")]
    Medium,
    #[serde(rename = "LongText")]
    Long,
}

impl LobSize {
    pub const fn max_bytes(self) -> u32 {
        match self {
            Self::Tiny => (1 << 8) - 1,
            Self::Normal => (1 << 16) - 1,
            Self::Medium => (1 << 24) - 1,
            Self::Long => (1 << 29) - 2,
        }
    }

    pub fn text_for_width(chars: u32, charset: CharacterSet) -> Result<Self, u32> {
        Self::for_width(chars, charset.max_bytes_per_char().into())
    }

    pub fn blob_for_width(bytes: u32) -> Result<Self, u32> {
        Self::for_width(bytes, 1)
    }

    // Each declaration threshold includes one byte above the assignment limit.
    fn for_width(width: u32, unit: u32) -> Result<Self, u32> {
        if width == 0 {
            return Ok(Self::Normal);
        }
        [Self::Tiny, Self::Normal, Self::Medium, Self::Long]
            .into_iter()
            .find(|size| width <= (size.max_bytes() + 1) / unit)
            .ok_or((Self::Long.max_bytes() + 1) / unit)
    }
}
