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

use crate::{utf8, TextCollation};
use std::{borrow::Cow, ops::Range};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EncodingError {
    InvalidInput { valid_up_to: usize },
    UnsupportedConversion,
    Capacity,
}

/// Only text has a character set. Byte strings have no encoding.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CharacterSet {
    Utf8mb4,
}

impl CharacterSet {
    pub const fn sql_name(self) -> &'static str {
        match self {
            Self::Utf8mb4 => "utf8mb4",
        }
    }

    pub fn from_sql_name(name: &[u8]) -> Option<Self> {
        if name.eq_ignore_ascii_case(b"utf8mb4")
            || name.eq_ignore_ascii_case(b"utf8")
            || name.eq_ignore_ascii_case(b"utf8mb3")
        {
            Some(Self::Utf8mb4)
        } else {
            None
        }
    }

    pub const fn max_bytes_per_char(self) -> u8 {
        match self {
            Self::Utf8mb4 => 4,
        }
    }

    pub const fn default_collation(self) -> TextCollation {
        match self {
            Self::Utf8mb4 => TextCollation::C,
        }
    }

    pub fn validate(self, bytes: &[u8]) -> Result<(), EncodingError> {
        match self {
            Self::Utf8mb4 => utf8::decode(bytes).map(|_| ()),
        }
    }

    /// Borrow the input when it already represents Rust text.
    pub fn decode(self, bytes: &[u8]) -> Result<Cow<'_, str>, EncodingError> {
        match self {
            Self::Utf8mb4 => utf8::decode(bytes).map(Cow::Borrowed),
        }
    }

    /// Rust strings are valid UTF-8, so the common path needs no conversion.
    pub fn encode(self, text: &str) -> Result<Cow<'_, [u8]>, EncodingError> {
        if self == Self::Utf8mb4 {
            Ok(Cow::Borrowed(text.as_bytes()))
        } else {
            Self::Utf8mb4.convert_to(self, text.as_bytes())
        }
    }

    pub fn char_count(self, bytes: &[u8]) -> Result<usize, EncodingError> {
        match self {
            Self::Utf8mb4 => Ok(utf8::decode(bytes)?.chars().count()),
        }
    }

    /// Validate one character at a time, ending at the first error. Offsets
    /// always refer to the original slice, including after skipped characters.
    #[inline]
    pub fn char_widths(
        self,
        bytes: &[u8],
    ) -> impl Iterator<Item = Result<usize, EncodingError>> + '_ {
        let mut tail = bytes;
        std::iter::from_fn(move || {
            if tail.is_empty() {
                return None;
            }
            let width = match self {
                Self::Utf8mb4 => utf8::first_width(tail),
            };
            if let Some(width) = width {
                tail = &tail[width..];
                Some(Ok(width))
            } else {
                let valid_up_to = bytes.len() - tail.len();
                tail = &[];
                Some(Err(EncodingError::InvalidInput { valid_up_to }))
            }
        })
    }

    /// (byte end, characters consumed). The unvisited suffix is not validated.
    pub fn prefix_by_chars(self, bytes: &[u8], n: usize) -> Result<(usize, usize), EncodingError> {
        // For long inputs that fit even in the single-byte case, let the
        // encoding use its bulk validator and count implementation.
        if n >= bytes.len() && bytes.len() >= 32 {
            return Ok((bytes.len(), self.char_count(bytes)?));
        }
        self.char_widths(bytes)
            .take(n)
            .try_fold((0, 0), |(end, count), width| Ok((end + width?, count + 1)))
    }

    pub fn prefix_by_bytes(self, bytes: &[u8], limit: usize) -> Result<&[u8], EncodingError> {
        match self {
            Self::Utf8mb4 => utf8::prefix(bytes, limit),
        }
    }

    pub fn char_range(
        self,
        bytes: &[u8],
        start: usize,
        count: usize,
    ) -> Result<Range<usize>, EncodingError> {
        let mut widths = self.char_widths(bytes);
        let offset = widths
            .by_ref()
            .take(start)
            .try_fold(0, |end, w| w.map(|n| end + n))?;
        let end = widths
            .take(count)
            .try_fold(offset, |end, w| w.map(|n| end + n))?;
        Ok(offset..end)
    }

    pub fn trim_end_spaces(self, bytes: &[u8]) -> &[u8] {
        match self {
            Self::Utf8mb4 => utf8::trim_end_spaces(bytes),
        }
    }

    pub fn append_spaces(self, out: &mut Vec<u8>, n: usize) -> Result<(), EncodingError> {
        match self {
            Self::Utf8mb4 => utf8::append_spaces(out, n),
        }
    }

    pub fn convert_to(self, dst: Self, bytes: &[u8]) -> Result<Cow<'_, [u8]>, EncodingError> {
        match (self, dst) {
            (Self::Utf8mb4, Self::Utf8mb4) => {
                self.validate(bytes)?;
                Ok(Cow::Borrowed(bytes))
            }
        }
    }
}
