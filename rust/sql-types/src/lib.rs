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

pub use sql_decimal::DecimalType;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SqlType {
    Integer(IntegerType),
    Bit(BitType),
    Decimal(DecimalType),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IntegerWidth {
    Bits8 = 8,
    Bits16 = 16,
    Bits24 = 24,
    Bits32 = 32,
    Bits64 = 64,
}

impl IntegerWidth {
    pub const fn from_bits(bits: u8) -> Option<Self> {
        match bits {
            8 => Some(Self::Bits8),
            16 => Some(Self::Bits16),
            24 => Some(Self::Bits24),
            32 => Some(Self::Bits32),
            64 => Some(Self::Bits64),
            _ => None,
        }
    }

    pub const fn unsigned_max(self) -> u64 {
        u64::MAX >> (u64::BITS - self as u32)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IntegerType {
    Signed(IntegerWidth),
    Unsigned(IntegerWidth),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BitType(u8);

impl BitType {
    pub const MAX_WIDTH: u8 = 64;

    pub fn declare(width: u64) -> Option<Self> {
        (width <= u64::from(Self::MAX_WIDTH)).then(|| Self(width.max(1) as u8))
    }

    pub const fn width(self) -> u8 {
        self.0
    }

    pub const fn max_value(self) -> u64 {
        u64::MAX >> (Self::MAX_WIDTH - self.width())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FractionalSecondsPrecision(u8);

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

impl TemporalType {
    pub const fn fractional_seconds(self) -> Option<FractionalSecondsPrecision> {
        match self {
            Self::Date | Self::Year => None,
            Self::DateTime(precision) | Self::Time(precision) | Self::Timestamp(precision) => {
                Some(precision)
            }
        }
    }
}
