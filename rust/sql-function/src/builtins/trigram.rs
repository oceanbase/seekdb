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

use crate::{FunctionCall, FunctionError};
use values::ScalarValue;

// Space, 0-9 and a-z: every trigram under the C locale fits a fixed bitset.
const SYMBOLS: usize = 37;
type Trigrams = [u64; (SYMBOLS * SYMBOLS * SYMBOLS).div_ceil(64)];

pub(crate) fn similarity(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    let left = extract_trigrams(&call.text(0)?, call)?;
    if left.iter().all(|word| *word == 0) {
        return Ok(ScalarValue::float(0.0));
    }
    let right = extract_trigrams(&call.text(1)?, call)?;
    let (mut shared, mut union) = (0, 0);
    for (l, r) in left.iter().zip(&right) {
        shared += (l & r).count_ones();
        union += (l | r).count_ones();
    }
    Ok(ScalarValue::float(shared as f32 / union as f32))
}

fn extract_trigrams(text: &str, call: &FunctionCall<'_>) -> Result<Trigrams, FunctionError> {
    let mut out = [0; _];
    let mut insert = |a: usize, b: usize, c: usize| {
        let index = (a * SYMBOLS + b) * SYMBOLS + c;
        out[index / 64] |= 1 << (index % 64);
    };
    let mut previous = [0; 2];
    // pg_trgm uses the database locale (C) for word boundaries and case folding.
    for (index, byte) in text.bytes().chain(*b" ").enumerate() {
        if index.is_multiple_of(4096) {
            call.context().control.check()?;
        }
        let next = match byte.to_ascii_lowercase() {
            digit @ b'0'..=b'9' => usize::from(digit - b'0') + 1,
            letter @ b'a'..=b'z' => usize::from(letter - b'a') + 11,
            _ => 0,
        };
        if next != 0 {
            insert(previous[0], previous[1], next);
            previous = [previous[1], next];
        } else if previous[1] != 0 {
            insert(previous[0], previous[1], 0);
            previous = [0; 2];
        }
    }
    Ok(out)
}
