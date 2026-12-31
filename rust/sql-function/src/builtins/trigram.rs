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

//! Scores of pg_trgm. A word is padded with two leading blanks and one
//! trailing blank, unlike the unpadded LIKE keys in the GIN index.

use crate::{FunctionCall, FunctionError};
use std::collections::HashMap;
use values::ScalarValue;

/// Shared trigrams divided by all distinct trigrams of both arguments.
pub(crate) fn similarity(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    // Each distinct trigram records which arguments contain it. The word
    // alphabet has 36 characters, so the map stays small for any input.
    let mut sides = HashMap::<[u8; 3], u8>::new();
    for (argument, side) in [(0, 1u8), (1, 2)] {
        visit_trigrams(call, &call.text(argument)?, |trigram| {
            *sides.entry(trigram).or_default() |= side;
        })?;
    }
    if sides.is_empty() {
        return Ok(ScalarValue::float(0.0));
    }
    let shared = sides.values().filter(|&&found| found == 3).count();
    Ok(ScalarValue::float(shared as f32 / sides.len() as f32))
}

/// PostgreSQL splits and folds words by the database's LC_CTYPE, ignoring
/// COLLATE. That locale is always C here: every non-ASCII character
/// separates words, and only ASCII letters have a lowercase form.
fn visit_trigrams(
    call: &FunctionCall<'_>, text: &str, mut visit: impl FnMut([u8; 3]),
) -> Result<(), FunctionError> {
    const BLANK: u8 = b' ';
    let mut previous = [BLANK; 2];
    // A blank after the text ends its last word.
    for (index, byte) in text.bytes().chain([BLANK]).enumerate() {
        if index.is_multiple_of(4096) {
            call.context().control.check()?;
        }
        let [first, second] = previous;
        if byte.is_ascii_alphanumeric() {
            let folded = byte.to_ascii_lowercase();
            visit([first, second, folded]);
            previous = [second, folded];
        } else if second != BLANK {
            visit([first, second, BLANK]);
            previous = [BLANK; 2];
        }
    }
    Ok(())
}
