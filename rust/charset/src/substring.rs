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

//! Byte ranges for slicing encoded text and byte strings.
use crate::{CharacterSet, EncodingError};
use std::ops::Range;

#[derive(Clone, Copy, Debug)]
pub enum Unit {
    Bytes,
    Characters(CharacterSet),
}

impl Unit {
    /// Positions are one-based. Negative positions count from the end.
    pub fn range(
        self,
        bytes: &[u8],
        position: i64,
        count: i64,
    ) -> Result<Range<usize>, EncodingError> {
        if position == 0 || count <= 0 || position.unsigned_abs() > bytes.len() as u64 {
            return Ok(0..0);
        }
        let count = usize::try_from(count).unwrap_or(usize::MAX);
        let start = if position > 0 {
            position as usize - 1
        } else {
            let length = match self {
                Self::Bytes => bytes.len(),
                Self::Characters(cs) => cs.char_count(bytes)?,
            };
            let Some(offset) = length.checked_sub(position.unsigned_abs() as usize) else {
                return Ok(0..0);
            };
            offset
        };
        match self {
            Self::Bytes => Ok(start..start.saturating_add(count).min(bytes.len())),
            Self::Characters(cs) => cs.char_range(bytes, start, count),
        }
    }
}
