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

//! pg_trgm scores distinct, padded word trigrams. LIKE index keys instead
//! describe unpadded, potentially lossy runs of pattern characters.

use crate::{FunctionCall, FunctionError};
use std::collections::HashSet;
use unicode_properties::{GeneralCategory, GeneralCategoryGroup, UnicodeGeneralCategory};
use values::ScalarValue;

pub(crate) fn similarity(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    let left = trigrams(call, &call.text(0)?)?;
    let right = trigrams(call, &call.text(1)?)?;
    let common = left.intersection(&right).count();
    let union = left.len() + right.len() - common;
    Ok(ScalarValue::float(if union == 0 {
        0.0
    } else {
        common as f32 / union as f32
    }))
}

fn trigrams(call: &FunctionCall<'_>, text: &str) -> Result<HashSet<[u8; 3]>, FunctionError> {
    let mut keys = HashSet::new();
    // Two leading spaces per word. The first separator, including the
    // sentinel at end of input, contributes exactly one trailing space.
    let (mut a, mut b) = (' ', ' ');
    for (i, c) in text.chars().chain([' ']).enumerate() {
        if i.is_multiple_of(4096) {
            call.context().control.check()?;
        }
        let word = if c.is_ascii() {
            c.is_ascii_alphanumeric()
        } else {
            c.general_category_group() == GeneralCategoryGroup::Letter
                || c.general_category() == GeneralCategory::DecimalNumber
        };
        if word {
            // PostgreSQL's libc lowercasing maps one character at a time.
            let c = c.to_lowercase().next().unwrap_or(c);
            keys.insert(compact([a, b, c]));
            (a, b) = (b, c);
        } else if b != ' ' {
            keys.insert(compact([a, b, ' ']));
            (a, b) = (' ', ' ');
        }
    }
    Ok(keys)
}

// PostgreSQL compact_trigram stores the first three bytes of the legacy
// CRC for multibyte windows. Collisions therefore affect the score.
fn compact(chars: [char; 3]) -> [u8; 3] {
    if chars.iter().all(char::is_ascii) {
        return chars.map(|c| c as u8);
    }
    // COMP_LEGACY_CRC32 indexes the reflected CRC-32 table from the high byte.
    const TABLE: [u32; 256] = {
        let mut table = [0; 256];
        let mut i = 0;
        while i < table.len() {
            let mut v = i as u32;
            let mut bit = 0;
            while bit < 8 {
                v = (v >> 1) ^ if v & 1 == 0 { 0 } else { 0xedb8_8320 };
                bit += 1;
            }
            table[i] = v;
            i += 1;
        }
        table
    };
    let mut crc = u32::MAX;
    for c in chars {
        for &byte in c.encode_utf8(&mut [0; 4]).as_bytes() {
            crc = (crc << 8) ^ TABLE[((crc >> 24) as u8 ^ byte) as usize];
        }
    }
    let [a, b, c, _] = (!crc).to_ne_bytes();
    [a, b, c]
}
