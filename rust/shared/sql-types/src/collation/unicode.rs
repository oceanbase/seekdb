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

use super::{decode_utf8, find, hash_padded_weights, hex, matches_at, skip_whitespace};
use std::cmp::Ordering;
use std::hash::Hasher;

pub(super) fn compare(left: &[u8], right: &[u8], pad_space: bool) -> Ordering {
    let mut left = Scanner::new(left);
    let mut right = Scanner::new(right);
    if !pad_space {
        return left.cmp(right);
    }
    let pad = UNICODE_WEIGHTS.character(0x20)[0];
    loop {
        match (left.next(), right.next()) {
            (Some(l), Some(r)) if l == r => {}
            (Some(l), Some(r)) => return l.cmp(&r),
            (Some(l), None) => return compare_suffix(l, left, pad),
            (None, Some(r)) => return compare_suffix(r, right, pad).reverse(),
            (None, None) => return Ordering::Equal,
        }
    }
}

pub(super) fn hash(text: &str, state: &mut impl Hasher) {
    hash_padded_weights(Scanner::new(text.as_bytes()), UNICODE_WEIGHTS.character(0x20)[0], state);
}

fn compare_suffix(first: u16, rest: Scanner<'_>, pad: u16) -> Ordering {
    std::iter::once(first)
        .chain(rest)
        .find(|&weight| weight != pad)
        .map_or(Ordering::Equal, |weight| weight.cmp(&pad))
}

struct Scanner<'a> {
    bytes: &'a [u8],
    explicit: &'static [u16],
    implicit_tail: Option<u16>,
}

impl<'a> Scanner<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self {
            bytes,
            explicit: &[],
            implicit_tail: None,
        }
    }
}

impl Iterator for Scanner<'_> {
    type Item = u16;

    fn next(&mut self) -> Option<Self::Item> {
        if let Some(weight) = self.implicit_tail.take() {
            return Some(weight);
        }
        loop {
            if let Some((&weight, tail)) = self.explicit.split_first() {
                if weight != 0 {
                    self.explicit = tail;
                    return Some(weight);
                }
                self.explicit = &[];
            }

            let (code, width) = decode_utf8(self.bytes)?;
            if (0xd800..=0xdfff).contains(&code) {
                return None;
            }
            self.bytes = &self.bytes[width..];
            let Ok(code) = u16::try_from(code) else {
                return Some(0xfffd);
            };

            self.explicit = UNICODE_WEIGHTS.character(code);
            if self.explicit.is_empty() {
                let base = match code {
                    0x3400..=0x4db5 => 0xfb80,
                    0x4e00..=0x9fa5 => 0xfb40,
                    _ => 0xfbc0,
                };
                self.implicit_tail = Some((code & 0x7fff) | 0x8000);
                return Some(base + (code >> 15));
            }
        }
    }
}

const SOURCE: &[u8] = include_bytes!("../../../../../src/oblib/lib/charset/ob_ctype_uca_tab.h");
const PAGE_WIDTHS: [usize; 256] = read_page_widths(SOURCE);
const WEIGHT_COUNT: usize = weight_count(&PAGE_WIDTHS);

struct UnicodeWeights {
    offsets: [usize; 256],
    weights: [u16; WEIGHT_COUNT],
}

impl UnicodeWeights {
    fn character(&self, code: u16) -> &[u16] {
        let code = usize::from(code);
        let page = code >> 8;
        let width = PAGE_WIDTHS[page];
        let start = self.offsets[page] + (code & 0xff) * width;
        &self.weights[start..start + width]
    }
}

// Use the same UCA 4.0 data as the SQL engine.
#[allow(long_running_const_eval)]
static UNICODE_WEIGHTS: UnicodeWeights = read_weights(SOURCE);

const fn read_page_widths(source: &[u8]) -> [usize; 256] {
    let name = b"ob_uca_length[256]";
    let mut table = source.len() - name.len();
    while !matches_at(source, name, table) {
        assert!(table > 0);
        table -= 1;
    }
    let mut cursor = find(source, b"{", table) + 1;
    let mut widths = [0; 256];
    let mut page = 0;
    while page < widths.len() {
        cursor = skip_whitespace(source, cursor);
        assert!(source[cursor].is_ascii_digit());
        widths[page] = (source[cursor] - b'0') as usize;
        cursor = skip_whitespace(source, cursor + 1);
        page += 1;
        if page < widths.len() {
            assert!(source[cursor] == b',');
            cursor += 1;
        }
    }
    assert!(matches_at(source, b"};", cursor));
    widths
}

const fn weight_count(widths: &[usize; 256]) -> usize {
    let mut page = 0;
    let mut count = 0;
    while page < widths.len() {
        count += widths[page] * 256;
        page += 1;
    }
    count
}

const fn read_weights(source: &[u8]) -> UnicodeWeights {
    let mut table = UnicodeWeights {
        offsets: [0; 256],
        weights: [0; WEIGHT_COUNT],
    };
    let prefix = b"static uint16 uca_";
    let mut cursor = 0;
    let mut page = 0;
    let mut offset = 0;
    while page < PAGE_WIDTHS.len() {
        let width = PAGE_WIDTHS[page];
        if width != 0 {
            cursor = find(source, prefix, cursor) + prefix.len();
            let page_id =
                hex(source[cursor]) * 256 + hex(source[cursor + 1]) * 16 + hex(source[cursor + 2]);
            assert!(page == page_id as usize);
            table.offsets[page] = offset;
            let end = offset + width * 256;
            cursor = find(source, b"{", cursor) + 1;
            while offset < end {
                cursor = find(source, b"0x", cursor) + 2;
                let weight = hex(source[cursor]) * 4096
                    + hex(source[cursor + 1]) * 256
                    + hex(source[cursor + 2]) * 16
                    + hex(source[cursor + 3]);
                assert!(!(offset - table.offsets[page] + 1).is_multiple_of(width) || weight == 0);
                table.weights[offset] = weight;
                cursor += 4;
                offset += 1;
            }
            assert!(matches_at(source, b"};", skip_whitespace(source, cursor)));
        }
        page += 1;
    }
    assert!(offset == WEIGHT_COUNT);
    table
}
