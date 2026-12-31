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

//! pg_trgm scores distinct, padded word trigrams. LIKE index keys
//! describe unpadded, potentially lossy runs of pattern characters.

use crate::{FunctionCall, FunctionError};
use std::collections::HashSet;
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
    let (mut a, mut b) = (b' ', b' ');
    // pg_trgm uses the database LC_CTYPE, independent of expression COLLATE.
    // Databases use the C locale, so every non-ASCII byte is a separator.
    for (i, c) in text.bytes().chain(std::iter::once(b' ')).enumerate() {
        if i.is_multiple_of(4096) {
            call.context().control.check()?;
        }
        if c.is_ascii_alphanumeric() {
            let c = c.to_ascii_lowercase();
            keys.insert([a, b, c]);
            (a, b) = (b, c);
        } else if b != b' ' {
            keys.insert([a, b, b' ']);
            (a, b) = (b' ', b' ');
        }
    }
    Ok(keys)
}
