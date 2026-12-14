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

//! Bind and validate type declarations after SQL syntax has been decoded.

use crate::{LogicalType, LogicalTypeId};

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

pub const INTEGER_DISPLAY_WIDTH_LIMIT: i16 = 255;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IntegerDeclarationError<'a> {
    InvalidParameter(&'a [u8]),
    DisplayWidthTooLarge,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TemporalDeclarationError<'a> {
    InvalidParameter(IntegerDeclarationError<'a>),
    FractionalPrecisionTooLarge(u64),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IntegerDeclaration {
    pub integer_type: crate::LogicalTypeId,
    pub declared_display_width: Option<i16>,
}

#[derive(Clone, Copy)]
pub struct IntegerDeclarationInput {
    pub integer_type: crate::LogicalTypeId,
    pub length: u64,
    pub boolean: bool,
}

impl IntegerDeclarationInput {
    pub fn bind<'a>(self) -> Result<IntegerDeclaration, IntegerDeclarationError<'a>> {
        // The existing declaration ABI stores explicit display width as signed i16.
        let width = if self.boolean { 1 } else { self.length as i16 };
        if width > INTEGER_DISPLAY_WIDTH_LIMIT {
            return Err(IntegerDeclarationError::DisplayWidthTooLarge);
        }
        Ok(IntegerDeclaration {
            integer_type: self.integer_type,
            declared_display_width: (width > 0).then_some(width),
        })
    }
}

#[derive(Clone, Copy)]
pub struct FloatingDeclaration {
    pub id: LogicalTypeId,
    pub precision: u64,
    pub scale: Option<u64>,
}

impl FloatingDeclaration {
    pub fn new(
        id: LogicalTypeId,
        unsigned: bool,
        zerofill: bool,
        precision: u64,
        scale: Option<u64>,
    ) -> Self {
        Self {
            id: match (id, unsigned || zerofill) {
                (LogicalTypeId::F32, true) => LogicalTypeId::UnsignedF32,
                (LogicalTypeId::F64, true) => LogicalTypeId::UnsignedF64,
                _ => id,
            },
            precision,
            scale,
        }
    }

    pub fn bind(self) -> Result<LogicalType, FloatingDeclarationError> {
        LogicalType::declare_floating(self.id, self.precision, self.scale)
    }
}

#[derive(Clone, Copy)]
pub struct StringDeclaration {
    pub width: u32,
    pub fixed: bool,
    pub binary: bool,
}

impl StringDeclaration {
    /// The catalog represents string widths as signed 32-bit lengths.
    pub fn width(length: u64) -> u32 {
        length.min(i32::MAX as u64) as u32
    }

    /// Return the SQL declaration limit if the width exceeds it.
    pub fn exceeded_limit(self) -> Option<u32> {
        let limit = match (self.binary, self.fixed) {
            (false, true) => crate::LogicalType::MAX_CHAR_WIDTH,
            (true, false) => crate::LogicalType::MAX_VARBINARY_BYTES,
            _ => return None,
        };
        (self.width > limit).then_some(limit)
    }
}

#[derive(Clone, Copy)]
pub struct StringDeclarationInput {
    pub length: u64,
    pub fixed: bool,
    pub binary: bool,
}

impl StringDeclarationInput {
    pub fn bind(self) -> StringDeclaration {
        StringDeclaration {
            width: StringDeclaration::width(self.length),
            fixed: self.fixed,
            binary: self.binary,
        }
    }
}
