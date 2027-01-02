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
use std::cell::OnceCell;
use values::ScalarValue;

const TRIGRAM_CHUNK_SIZE: usize = 4096;
const SORT_LIMIT: usize = 64;
const ALPHABET: u16 = 37;

pub(crate) fn trigram_similarity(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    // Only reorder multi-chunk scans. An empty set can skip the longer input entirely.
    let len = |i| {
        call.value(i)?
            .as_bytes()?
            .map(<[u8]>::len)
            .ok_or(FunctionError::TypeMismatch)
    };
    let left_len = len(0)?;
    let (first, second) = if left_len > TRIGRAM_CHUNK_SIZE && len(1)? < left_len {
        (1, 0)
    } else {
        (0, 1)
    };
    let cache = call.context().services.trigram_cache();
    let left = input_trigrams(call, cache, first)?;
    if left.len() == 0 {
        return Ok(ScalarValue::float(0.0));
    }
    let right = input_trigrams(call, cache, second)?;
    let common = left.intersection(&right);
    let union = left.len() + right.len() - common;
    Ok(ScalarValue::float(common as f32 / union as f32))
}

/// Scoped to one execution. Only the first eligible value per argument
/// is retained, so varying columns never churn the cache.
#[derive(Default)]
pub struct TrigramCache([OnceCell<Box<Entry>>; 2]);

struct Entry {
    text: String,
    keys: Trigrams,
}

enum Input<'a> {
    Shared(&'a Trigrams),
    Owned(Trigrams),
}

impl std::ops::Deref for Input<'_> {
    type Target = Trigrams;

    fn deref(&self) -> &Trigrams {
        match self {
            Self::Shared(keys) => keys,
            Self::Owned(keys) => keys,
        }
    }
}

fn input_trigrams<'a>(
    call: &FunctionCall<'_>,
    cache: Option<&'a TrigramCache>,
    index: usize,
) -> Result<Input<'a>, FunctionError> {
    let text = call.text(index)?;
    // The same execution may evaluate several calls and parameter sets.
    // Only reuse an exact match on decoded text, never just the argument slot.
    if let Some(cache) = cache.filter(|_| (8..=TRIGRAM_CHUNK_SIZE).contains(&text.len())) {
        let slot = &cache.0[index];
        if let Some(entry) = slot.get() {
            if entry.text == text {
                call.context().control.check()?;
                return Ok(Input::Shared(&entry.keys));
            }
        } else {
            let keys = word_trigrams(call, &text)?;
            let entry = slot.get_or_init(|| {
                Box::new(Entry {
                    text: text.into_owned(),
                    keys,
                })
            });
            return Ok(Input::Shared(&entry.keys));
        }
    }
    Ok(Input::Owned(word_trigrams(call, &text)?))
}

// Short words need only a few keys. Bound sorting work on longer input
// and keep scratch space independent of the length of a document.
enum Trigrams {
    Sorted(Vec<u16>),
    Bitmap { words: Vec<u64>, count: usize },
}

impl Trigrams {
    fn len(&self) -> usize {
        match self {
            Self::Sorted(keys) => keys.len(),
            Self::Bitmap { count, .. } => *count,
        }
    }

    fn intersection(&self, other: &Self) -> usize {
        match (self, other) {
            (Self::Sorted(left), Self::Sorted(right)) => {
                let mut remaining = right.iter().peekable();
                let mut common = 0;
                for key in left {
                    while remaining.next_if(|&candidate| candidate < key).is_some() {}
                    common +=
                        usize::from(remaining.next_if(|&candidate| candidate == key).is_some());
                }
                common
            }
            (Self::Sorted(keys), Self::Bitmap { words, .. })
            | (Self::Bitmap { words, .. }, Self::Sorted(keys)) => keys
                .iter()
                .filter(|&&key| words[usize::from(key) / 64] & (1 << (key % 64)) != 0)
                .count(),
            (Self::Bitmap { words: left, .. }, Self::Bitmap { words: right, .. }) => left
                .iter()
                .zip(right)
                .map(|(a, b)| (a & b).count_ones() as usize)
                .sum(),
        }
    }
}

fn word_trigrams(call: &FunctionCall<'_>, text: &str) -> Result<Trigrams, FunctionError> {
    if text.len() <= SORT_LIMIT {
        let mut keys = Vec::with_capacity(text.len() + 1);
        visit_trigrams(call, text, |key| keys.push(key))?;
        keys.sort_unstable();
        keys.dedup();
        Ok(Trigrams::Sorted(keys))
    } else {
        let mut words = vec![0u64; usize::from(ALPHABET).pow(3).div_ceil(64)];
        let mut count = 0;
        visit_trigrams(call, text, |key| {
            let word = &mut words[usize::from(key) / 64];
            let mask = 1 << (key % 64);
            count += usize::from(*word & mask == 0);
            *word |= mask;
        })?;
        Ok(Trigrams::Bitmap { words, count })
    }
}

fn visit_trigrams(
    call: &FunctionCall<'_>,
    text: &str,
    mut visit: impl FnMut(u16),
) -> Result<(), FunctionError> {
    // LC_CTYPE=C gives us padding (0), folded letters (1..=26) and digits
    // (27..=36). Base 37 is exact: the largest key is 37^3 - 1 = 50,652.
    fn encode([a, b]: [u16; 2], c: u16) -> u16 {
        (a * ALPHABET + b) * ALPHABET + c
    }

    // Chunk boundaries are cancellation points, not word boundaries.
    let mut previous = [0; 2];
    for chunk in text.as_bytes().chunks(TRIGRAM_CHUNK_SIZE) {
        call.context().control.check()?;
        for &byte in chunk {
            let next = match byte.to_ascii_lowercase() {
                c @ b'a'..=b'z' => u16::from(c - b'a') + 1,
                c @ b'0'..=b'9' => u16::from(c - b'0') + 27,
                _ if previous[1] != 0 => 0,
                _ => continue,
            };
            visit(encode(previous, next));
            previous = if next == 0 {
                [0; 2]
            } else {
                [previous[1], next]
            };
        }
    }
    if previous[1] != 0 {
        visit(encode(previous, 0));
    }
    Ok(())
}
