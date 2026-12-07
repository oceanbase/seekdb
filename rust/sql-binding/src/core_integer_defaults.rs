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

use sql_types::IntegerType;
use std::num::IntErrorKind;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum IntegerDefault {
    Signed(i64),
    Unsigned(u64),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DecodeError {
    Invalid,
    OutOfRange,
}

pub(crate) struct StoredDefaults<'a> {
    pub original: Option<&'a [u8]>,
    pub current: Option<&'a [u8]>,
    pub original_v2: Option<&'a [u8]>,
    pub current_v2: Option<&'a [u8]>,
}

impl StoredDefaults<'_> {
    pub fn decode(
        self,
        kind: IntegerType,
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

fn decode_integer(kind: IntegerType, raw: &[u8]) -> Result<IntegerDefault, DecodeError> {
    let text = std::str::from_utf8(raw).map_err(|_| DecodeError::Invalid)?;
    let value = text.parse::<i128>().map_err(|error| match error.kind() {
        IntErrorKind::PosOverflow | IntErrorKind::NegOverflow => DecodeError::OutOfRange,
        _ => DecodeError::Invalid,
    })?;
    match kind {
        IntegerType::Signed(width) => {
            let max = i128::from(width.unsigned_max() >> 1);
            if !(-max - 1..=max).contains(&value) {
                return Err(DecodeError::OutOfRange);
            }
            Ok(IntegerDefault::Signed(value as i64))
        }
        IntegerType::Unsigned(width) => {
            if !(0..=i128::from(width.unsigned_max())).contains(&value) {
                return Err(DecodeError::OutOfRange);
            }
            Ok(IntegerDefault::Unsigned(value as u64))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sql_types::IntegerWidth;

    #[test]
    fn integer_defaults_validate_width_without_datetime_context() {
        let tiny = IntegerType::Signed(IntegerWidth::Bits8);
        let big = IntegerType::Unsigned(IntegerWidth::Bits64);
        assert_eq!(decode_integer(tiny, b"-128"), Ok(IntegerDefault::Signed(-128)));
        assert_eq!(decode_integer(tiny, b"128"), Err(DecodeError::OutOfRange));
        assert_eq!(decode_integer(big, b"18446744073709551615"), Ok(IntegerDefault::Unsigned(u64::MAX)));
        assert_eq!(decode_integer(big, b"18446744073709551616"), Err(DecodeError::OutOfRange));
        assert_eq!(decode_integer(big, b"-1"), Err(DecodeError::OutOfRange));
    }

    #[test]
    fn stored_defaults_replace_with_v2_only_after_checking_v1() {
        let kind = IntegerType::Signed(IntegerWidth::Bits64);
        let mut fields = StoredDefaults {
            original: Some(b"12"),
            current: Some(b"3"),
            original_v2: Some(b"-5"),
            current_v2: None,
        };
        assert_eq!(
            StoredDefaults { ..fields }.decode(kind),
            Ok((Some(IntegerDefault::Signed(-5)), Some(IntegerDefault::Signed(3)))),
        );
        fields.original = Some(b"");
        assert_eq!(fields.decode(kind), Err(DecodeError::Invalid));
    }
}
