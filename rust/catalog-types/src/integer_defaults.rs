// Copyright (c) 2026 OceanBase.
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

use std::num::IntErrorKind;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IntegerDefault {
    Signed(i64),
    Unsigned(u64),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecodeError {
    Invalid,
    OutOfRange,
}

pub struct StoredDefaults<'a> {
    pub original: Option<&'a [u8]>,
    pub current: Option<&'a [u8]>,
    pub original_v2: Option<&'a [u8]>,
    pub current_v2: Option<&'a [u8]>,
}

impl StoredDefaults<'_> {
    pub fn decode(
        self,
        kind: sql_types::IntegerWidth,
    ) -> Result<(Option<IntegerDefault>, Option<IntegerDefault>), DecodeError> {
        let decode = |bytes: Option<&[u8]>| bytes.map(|raw| decode_integer(kind, raw)).transpose();
        // Validate each field in storage order, including fields superseded by v2.
        let original = decode(self.original)?;
        let current = decode(self.current)?;
        let original_v2 = decode(self.original_v2)?;
        let current_v2 = decode(self.current_v2)?;
        Ok((original_v2.or(original), current_v2.or(current)))
    }
}

pub fn decode_integer(
    kind: sql_types::IntegerWidth,
    raw: &[u8],
) -> Result<IntegerDefault, DecodeError> {
    let text = std::str::from_utf8(raw).map_err(|_| DecodeError::Invalid)?;
    let value = text.parse::<i128>().map_err(|error| match error.kind() {
        IntErrorKind::PosOverflow | IntErrorKind::NegOverflow => DecodeError::OutOfRange,
        _ => DecodeError::Invalid,
    })?;
    let (min, max) = kind.bounds();
    if !(min..=max).contains(&value) {
        return Err(DecodeError::OutOfRange);
    }
    Ok(if kind.is_signed_integer() {
        IntegerDefault::Signed(value as i64)
    } else {
        IntegerDefault::Unsigned(value as u64)
    })
}
