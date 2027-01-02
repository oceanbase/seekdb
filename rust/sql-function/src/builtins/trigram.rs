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

//! Word trigrams for pg_trgm. The lossy GIN keys for LIKE use different
//! boundaries and case folding, and do not include padding.

use crate::{FunctionCall, FunctionError};
use std::collections::HashSet;
use values::ScalarValue;

pub(crate) fn trgm_similarity(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    let left = trigrams(&call.text(0)?);
    let right = trigrams(&call.text(1)?);
    let shared = left.intersection(&right).count();
    let total = left.len() + right.len() - shared;
    Ok(ScalarValue::float(if total == 0 {
        0.0
    } else {
        shared as f32 / total as f32
    }))
}

fn trigrams(text: &str) -> HashSet<[u8; 3]> {
    let mut keys = HashSet::new();
    for word in text
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
    {
        let mut previous = [' ', ' '];
        for c in word.chars().chain([' ']) {
            // Like towlower in the UTF-8 locale, map one character to one
            // character, including the dotted capital I.
            let next = c.to_lowercase().next().unwrap_or(c);
            keys.insert(compact([previous[0], previous[1], next]));
            previous = [previous[1], next];
        }
    }
    keys
}

// pg_trgm stores three bytes per key, even for multibyte characters.
// Its legacy CRC uses the reflected polynomial with a left-shifting update.
fn compact(chars: [char; 3]) -> [u8; 3] {
    if chars.iter().all(char::is_ascii) {
        return chars.map(|c| c as u8);
    }
    const TABLE: [u32; 256] = {
        let mut table = [0; 256];
        let mut i = 0;
        while i < 256 {
            let mut crc = i as u32;
            let mut bit = 0;
            while bit < 8 {
                crc = (crc >> 1) ^ if crc & 1 == 0 { 0 } else { 0xedb8_8320 };
                bit += 1;
            }
            table[i] = crc;
            i += 1;
        }
        table
    };
    let mut crc = u32::MAX;
    for c in chars {
        let mut buf = [0; 4];
        for &b in c.encode_utf8(&mut buf).as_bytes() {
            let index = (crc >> 24) as u8 ^ b;
            crc = (crc << 8) ^ TABLE[usize::from(index)];
        }
    }
    let [a, b, c, _] = (!crc).to_ne_bytes();
    [a, b, c]
}
