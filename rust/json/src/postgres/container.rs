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

//! Cursor over already validated jsonb text. Keep offsets rather than
//! decoded child values. A caller may interrupt long scans, including scans
//! needed to compute the binary offsets exposed by keyvalue().
use super::{numeric_size, Error};
use std::ops::Range;

pub struct Entry {
    pub key: Option<String>,
    pub value: Range<usize>,
}

#[derive(Clone, Copy)]
pub struct ContainerCursor {
    pos: usize,
}

impl Default for ContainerCursor {
    fn default() -> Self {
        Self { pos: 1 }
    }
}

impl ContainerCursor {
    pub fn done(&self, input: &str) -> bool {
        self.pos >= input.len().saturating_sub(1)
    }

    pub fn read<E: From<Error>>(
        &mut self,
        input: &str,
        check: &mut impl FnMut(usize) -> Result<(), E>,
    ) -> Result<Option<Entry>, E> {
        if self.done(input) {
            return Ok(None);
        }
        check(1)?;
        let start = |pos| input.len() - input[pos..].trim_start().len();
        let mut lo = start(self.pos);
        if lo + 1 >= input.len() {
            return Ok(None);
        }
        let key = if input.starts_with('{') {
            let mut keys = serde_json::Deserializer::from_str(&input[lo..]).into_iter::<String>();
            let key = keys.next().ok_or(Error::Syntax)?.map_err(Error::from)?;
            let colon = start(lo + keys.byte_offset());
            if input.as_bytes().get(colon) != Some(&b':') {
                return Err(Error::Syntax.into());
            }
            lo = start(colon + 1);
            Some(key)
        } else {
            None
        };

        // Stop at a separator in the current container. Do not allocate or
        // recursively deserialize an entire subtree to skip a single value.
        let mut depth = 0usize;
        let mut quoted = false;
        let mut escape = false;
        for (i, &byte) in input.as_bytes()[lo..].iter().enumerate() {
            if i != 0 && i % 2048 == 0 {
                check(2048)?;
            }
            if escape {
                escape = false;
                continue;
            }
            match byte {
                b'\\' if quoted => escape = true,
                b'"' => quoted = !quoted,
                _ if quoted => (),
                b'[' | b'{' => depth += 1,
                b',' | b']' | b'}' if depth == 0 => {
                    let value = input[lo..lo + i].trim_end();
                    if value.is_empty() {
                        return Err(Error::Syntax.into());
                    }
                    self.pos = lo + i + usize::from(byte == b',');
                    return Ok(Some(Entry {
                        key,
                        value: lo..lo + value.len(),
                    }));
                }
                b']' | b'}' => depth -= 1,
                _ => (),
            }
        }
        Err(Error::Syntax.into())
    }
}

/// Keys and the JEntry table precede child data in a JsonbContainer.
pub fn container_header<E: From<Error>>(
    input: &str,
    check: &mut impl FnMut(usize) -> Result<(), E>,
) -> Result<usize, E> {
    let mut cursor = ContainerCursor::default();
    let mut size = 4;
    while let Some(entry) = cursor.read(input, check)? {
        size += entry.key.map_or(4, |k| 8 + k.len());
    }
    Ok(size)
}

pub fn end_offset<E: From<Error>>(
    raw: &str,
    offset: usize,
    check: &mut impl FnMut(usize) -> Result<(), E>,
) -> Result<usize, E> {
    fn measure<E: From<Error>>(
        raw: &str,
        offset: usize,
        depth: u32,
        check: &mut impl FnMut(usize) -> Result<(), E>,
    ) -> Result<usize, E> {
        if depth > crate::DEFAULT_MAX_DEPTH {
            return Err(Error::Depth.into());
        }
        Ok(match raw.as_bytes().first().ok_or(Error::Syntax)? {
            b'{' | b'[' => {
                // Array entries occupy whole words and cannot affect padding.
                let array = raw.starts_with('[');
                let mut end = offset.next_multiple_of(4)
                    + if array {
                        4
                    } else {
                        container_header(raw, check)?
                    };
                let mut cursor = ContainerCursor::default();
                while let Some(entry) = cursor.read(raw, check)? {
                    if array {
                        end += 4;
                    }
                    end = measure(&raw[entry.value], end, depth + 1, check)?;
                }
                end
            }
            b'"' => {
                offset
                    + if raw.as_bytes().contains(&b'\\') {
                        serde_json::from_str::<String>(raw)
                            .map_err(Error::from)?
                            .len()
                    } else {
                        raw.len() - 2
                    }
            }
            b't' | b'f' | b'n' => offset,
            _ => offset.next_multiple_of(4) + numeric_size(raw),
        })
    }
    measure(raw, offset, 0, check)
}
