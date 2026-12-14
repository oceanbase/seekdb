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

use super::weights::{UNICODE_WEIGHTS, UNICODE_WIDTHS};
use super::{decode_utf8, hash_padded_weights};
use std::cmp::Ordering;
use std::hash::Hasher;

pub(super) fn compare(left: &[u8], right: &[u8], pad_space: bool) -> Ordering {
    let mut left = Scanner::new(left);
    let mut right = Scanner::new(right);
    if !pad_space {
        return left.cmp(right);
    }
    let pad = character(0x20)[0];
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
    hash_padded_weights(Scanner::new(text.as_bytes()), character(0x20)[0], state);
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

            self.explicit = character(code);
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

fn character(code: u16) -> &'static [u16] {
    let code = usize::from(code);
    let page = code >> 8;
    let width = UNICODE_WIDTHS[page];
    let start = PAGE_OFFSETS[page] + (code & 0xff) * width;
    &UNICODE_WEIGHTS[start..start + width]
}

const PAGE_OFFSETS: [usize; 256] = {
    let mut offsets = [0; 256];
    let mut page = 0;
    let mut offset = 0;
    while page < offsets.len() {
        offsets[page] = offset;
        offset += UNICODE_WIDTHS[page] * 256;
        page += 1;
    }
    assert!(offset == UNICODE_WEIGHTS.len());
    offsets
};
