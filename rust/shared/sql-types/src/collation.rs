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
use std::hash::{Hash, Hasher};

mod unicode;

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
            Utf8mb4Bin => self.text.trim_end_matches(' ').as_bytes().hash(state),
            Utf8mb4GeneralCi => hash_utf8mb4_general_ci(self.text, state),
            Utf8mb4UnicodeCi => unicode::hash(self.text, state),
        }
    }
}

/// Hash a general-ci value without normalizing away the stored source bytes.
pub fn hash_utf8mb4_general_ci(text: &str, state: &mut impl Hasher) {
    hash_padded_weights(text.chars().map(|character| general_weight(u32::from(character))), general_weight(32), state);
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
        let page = GENERAL_WEIGHTS.page_index[code >> 8];
        if page == u8::MAX {
            code as u16
        } else {
            GENERAL_WEIGHTS.pages[usize::from(page)][code & 0xff]
        }
    }
}

struct WeightTable {
    page_index: [u8; 256],
    pages: [[u16; 256]; 11],
}

// Compile the existing charset weights into a Rust table so C++ and Rust share one source.
static GENERAL_WEIGHTS: WeightTable = read_general_weights(include_bytes!(
    "../../../../src/oblib/lib/charset/ob_ctype_utf8_tab.h"
));

const fn read_general_weights(source: &[u8]) -> WeightTable {
    let prefix = b"ObUnicaseInfoChar utf8_plane";
    let table = find(source, b"ob_unicase_pages_default[256]", 0);
    let mut out = WeightTable {
        page_index: [u8::MAX; 256],
        pages: [[0; 256]; 11],
    };
    let mut cursor = 0;
    let mut page = 0;
    while page < out.pages.len() {
        cursor = find(source, prefix, cursor) + prefix.len();
        assert!(cursor < table);
        let high = hex(source[cursor]) * 16 + hex(source[cursor + 1]);
        assert!(out.page_index[high as usize] == u8::MAX);
        out.page_index[high as usize] = page as u8;
        cursor = find(source, b"[]={", cursor) + 4;
        let mut low = 0;
        while low < 256 {
            cursor = find(source, b"{0x", cursor);
            assert!(source[cursor + 7] == b',' && source[cursor + 14] == b',');
            assert!(source[cursor + 15] == b'0' && source[cursor + 16] == b'x');
            assert!(source[cursor + 21] == b'}');
            let mut weight = 0;
            let mut digit = 17;
            while digit <= 20 {
                weight = weight * 16 + hex(source[cursor + digit]);
                digit += 1;
            }
            out.pages[page][low] = weight;
            low += 1;
            cursor += 22;
        }
        assert!(matches_at(source, b"};", skip_whitespace(source, cursor)));
        page += 1;
    }
    cursor = find(source, b"{", table) + 1;
    let mut high = 0;
    while high < out.page_index.len() {
        cursor = skip_whitespace(source, cursor);
        if out.page_index[high] == u8::MAX {
            assert!(matches_at(source, b"NULL", cursor));
            cursor += 4;
        } else {
            let name = b"utf8_plane";
            assert!(matches_at(source, name, cursor));
            cursor += name.len();
            assert!(hex(source[cursor]) * 16 + hex(source[cursor + 1]) == high as u16);
            cursor += 2;
        }
        cursor = skip_whitespace(source, cursor);
        high += 1;
        if high < out.page_index.len() {
            assert!(source[cursor] == b',');
            cursor += 1;
        }
    }
    assert!(matches_at(source, b"};", cursor));
    out
}

const fn skip_whitespace(source: &[u8], mut start: usize) -> usize {
    while source[start].is_ascii_whitespace() {
        start += 1;
    }
    start
}

const fn find(source: &[u8], needle: &[u8], mut start: usize) -> usize {
    while start + needle.len() <= source.len() {
        if matches_at(source, needle, start) {
            return start;
        }
        start += 1;
    }
    panic!("missing UTF8MB4 collation data")
}

const fn matches_at(source: &[u8], needle: &[u8], start: usize) -> bool {
    let mut index = 0;
    while index < needle.len() && source[start + index] == needle[index] {
        index += 1;
    }
    index == needle.len()
}

const fn hex(byte: u8) -> u16 {
    match byte {
        b'0'..=b'9' => (byte - b'0') as u16,
        b'A'..=b'F' => (byte - b'A' + 10) as u16,
        _ => panic!("invalid UTF8MB4 weight"),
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
            let (left, right) = (TextKey::new(collation, left), TextKey::new(collation, right));
            assert_eq!(left, right);
            assert_eq!(hash(left), hash(right));
        }
        assert_ne!(TextKey::new(Utf8mb4Bin, "É"), TextKey::new(Utf8mb4Bin, "é"));
        assert_ne!(TextKey::new(Utf8mb4GeneralCi, "a"), TextKey::new(Utf8mb4UnicodeCi, "a"));
    }
}
