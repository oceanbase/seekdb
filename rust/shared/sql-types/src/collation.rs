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

use std::cmp::Ordering;
use std::collections::TryReserveError;
use std::hash::{Hash, Hasher};

mod unicode;
pub mod utf8mb4;
mod weights;

use weights::{GENERAL_PAGE_INDEX, GENERAL_PAGES};

use crate::TextCollation::{self, Utf8mb4Bin, Utf8mb4GeneralCi, Utf8mb4UnicodeCi};

pub fn compare(collation: TextCollation, left: &[u8], right: &[u8]) -> Ordering {
    match collation {
        Utf8mb4Bin => {
            let common = left.len().min(right.len());
            left[..common]
                .cmp(&right[..common])
                .then_with(|| compare_pad_space(&left[common..], &right[common..]))
        }
        Utf8mb4GeneralCi => compare_general_ci(left, right, true),
        Utf8mb4UnicodeCi => unicode::compare(left, right, true),
    }
}

pub fn compare_no_pad(collation: TextCollation, left: &[u8], right: &[u8]) -> Ordering {
    match collation {
        Utf8mb4Bin => left.cmp(right),
        Utf8mb4GeneralCi => compare_general_ci(left, right, false),
        Utf8mb4UnicodeCi => unicode::compare(left, right, false),
    }
}

/// A validated UTF-8 key for operators that use SQL text equality.
#[derive(Clone, Copy, Debug)]
pub struct TextKey<'a> {
    collation: TextCollation,
    text: &'a str,
}

impl<'a> TextKey<'a> {
    pub fn new(collation: TextCollation, text: &'a str) -> Self {
        Self { collation, text }
    }
}

impl PartialEq for TextKey<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.collation == other.collation
            && compare(self.collation, self.text.as_bytes(), other.text.as_bytes()).is_eq()
    }
}

impl Eq for TextKey<'_> {}

impl Hash for TextKey<'_> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.collation.hash(state);
        match self.collation {
            Utf8mb4GeneralCi => hash_utf8mb4_general_ci(self.text, state),
            collation => hash_utf8mb4(collation, self.text.as_bytes(), state),
        }
    }
}

/// Hash a general-ci value without normalizing away the stored source bytes.
pub fn hash_utf8mb4_general_ci(text: &str, state: &mut impl Hasher) {
    hash_padded_weights(text.chars().map(|character| general_weight(u32::from(character))), general_weight(32), state);
}

/// Hash valid UTF8MB4 using the same equality as the padded collation comparator.
pub fn hash_utf8mb4(collation: TextCollation, bytes: &[u8], state: &mut impl Hasher) {
    match collation {
        Utf8mb4Bin => without_trailing_spaces(bytes).hash(state),
        Utf8mb4GeneralCi => hash_padded_weights(general_weights(bytes), general_weight(32), state),
        Utf8mb4UnicodeCi => hash_padded_weights(unicode::weights(bytes), unicode::space_weight(), state),
    }
}

/// Encode the padded equality of valid UTF8MB4, for equality lookups on byte keys.
pub fn utf8mb4_equality_key(
    collation: TextCollation,
    bytes: &[u8],
) -> Result<Vec<u8>, TryReserveError> {
    match collation {
        Utf8mb4Bin => {
            let bytes = without_trailing_spaces(bytes);
            let mut key = Vec::new();
            key.try_reserve_exact(bytes.len())?;
            key.extend_from_slice(bytes);
            Ok(key)
        }
        Utf8mb4GeneralCi => padded_equality_key(general_weights(bytes), general_weight(32)),
        Utf8mb4UnicodeCi => padded_equality_key(unicode::weights(bytes), unicode::space_weight()),
    }
}

fn without_trailing_spaces(mut bytes: &[u8]) -> &[u8] {
    while let Some((b' ', prefix)) = bytes.split_last() {
        bytes = prefix;
    }
    bytes
}

fn general_weights(mut bytes: &[u8]) -> impl Iterator<Item = u16> + '_ {
    std::iter::from_fn(move || {
        let (code, width) = decode_utf8(bytes)?;
        bytes = &bytes[width..];
        Some(general_weight(code))
    })
}

fn padded_equality_key(
    weights: impl Iterator<Item = u16>,
    pad: u16,
) -> Result<Vec<u8>, TryReserveError> {
    let mut key = Vec::new();
    let mut len_without_pad = 0;
    for weight in weights {
        key.try_reserve(2)?;
        key.extend_from_slice(&weight.to_be_bytes());
        if weight != pad {
            len_without_pad = key.len();
        }
    }
    key.truncate(len_without_pad);
    Ok(key)
}

fn hash_padded_weights(weights: impl Iterator<Item = u16>, pad: u16, state: &mut impl Hasher) {
    let mut pending_spaces = 0;
    let mut count = 0;
    for weight in weights {
        if weight == pad {
            pending_spaces += 1;
        } else {
            for _ in 0..pending_spaces {
                state.write_u16(pad);
            }
            state.write_u16(weight);
            count += pending_spaces + 1;
            pending_spaces = 0;
        }
    }
    state.write_usize(count);
}

fn compare_pad_space(left: &[u8], right: &[u8]) -> Ordering {
    fn suffix_order(suffix: &[u8]) -> Ordering {
        suffix
            .iter()
            .find(|&&byte| byte != b' ')
            .map_or(Ordering::Equal, |byte| byte.cmp(&b' '))
    }

    suffix_order(left).then_with(|| suffix_order(right).reverse())
}

fn compare_general_ci(mut left: &[u8], mut right: &[u8], pad_space: bool) -> Ordering {
    while !left.is_empty() && !right.is_empty() {
        let (Some((l, l_width)), Some((r, r_width))) = (decode_utf8(left), decode_utf8(right)) else {
            return left.cmp(right);
        };
        let order = general_weight(l).cmp(&general_weight(r));
        if order != Ordering::Equal {
            return order;
        }
        left = &left[l_width..];
        right = &right[r_width..];
    }
    if pad_space {
        compare_pad_space(left, right)
    } else {
        left.len().cmp(&right.len())
    }
}

// The collation compares encoded code points, including surrogate encodings in SQL text.
pub fn decode_utf8(bytes: &[u8]) -> Option<(u32, usize)> {
    let lead = *bytes.first()?;
    let (width, min, max) = match lead {
        0..=0x7f => return Some((u32::from(lead), 1)),
        0xc2..=0xdf => (2, 0x80, 0xbf),
        0xe0 => (3, 0xa0, 0xbf),
        0xe1..=0xef => (3, 0x80, 0xbf),
        0xf0 => (4, 0x90, 0xbf),
        0xf1..=0xf3 => (4, 0x80, 0xbf),
        0xf4 => (4, 0x80, 0x8f),
        _ => return None,
    };
    let tail = bytes.get(1..width)?;
    if !(min..=max).contains(&tail[0]) {
        return None;
    }
    let mut code = u32::from(lead & (0x7f >> width));
    for &byte in tail {
        if byte & 0xc0 != 0x80 {
            return None;
        }
        code = (code << 6) | u32::from(byte & 0x3f);
    }
    Some((code, width))
}

fn general_weight(code: u32) -> u16 {
    if code > u16::MAX.into() {
        0xfffd
    } else {
        let code = code as usize;
        let page = GENERAL_PAGE_INDEX[code >> 8];
        if page == u8::MAX {
            code as u16
        } else {
            GENERAL_PAGES[usize::from(page)][code & 0xff]
        }
    }
}

#[cfg(test)]
mod tests {
    use std::hash::{DefaultHasher, Hasher};

    use super::*;

    #[test]
    fn text_keys_share_sql_equality_and_hashing() {
        let hash = |key: TextKey<'_>| {
            let mut state = DefaultHasher::new();
            key.hash(&mut state);
            state.finish()
        };
        for (collation, left, right) in [
            (Utf8mb4GeneralCi, "É ", "e"),
            (Utf8mb4GeneralCi, "X", "x   "),
            (Utf8mb4GeneralCi, " ", ""),
            (Utf8mb4GeneralCi, "😀", "🚀"),
            (Utf8mb4Bin, "É", "É  "),
            (Utf8mb4UnicodeCi, "straße ", "strasse"),
            (Utf8mb4UnicodeCi, "é", "E\u{301}  "),
        ] {
            assert_eq!(
                utf8mb4_equality_key(collation, left.as_bytes()).unwrap(),
                utf8mb4_equality_key(collation, right.as_bytes()).unwrap()
            );
            let (left, right) = (TextKey::new(collation, left), TextKey::new(collation, right));
            assert_eq!(left, right);
            assert_eq!(hash(left), hash(right));
        }
        assert_ne!(
            utf8mb4_equality_key(Utf8mb4Bin, "É".as_bytes()).unwrap(),
            utf8mb4_equality_key(Utf8mb4Bin, "é".as_bytes()).unwrap()
        );
        assert_ne!(TextKey::new(Utf8mb4Bin, "É"), TextKey::new(Utf8mb4Bin, "é"));
        assert_ne!(TextKey::new(Utf8mb4GeneralCi, "a"), TextKey::new(Utf8mb4UnicodeCi, "a"));
    }
}
