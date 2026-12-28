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

//! Borrow elements of a normalized jsonb array without decoding its tail.
//! RawValue preserves decimal scale and the exact boundaries of nested values.
use super::{end_offset, Error, RawValue};

pub struct ArrayCursor<T> {
    input: T,
    position: usize,
    layout: Option<(u64, usize)>,
}

impl<T: AsRef<str>> ArrayCursor<T> {
    pub fn new(input: T) -> Result<Self, Error> {
        let raw = input.as_ref();
        if !raw.starts_with('[') || !raw.ends_with(']') {
            return Err(Error::Syntax);
        }
        Ok(Self {
            input,
            position: 1,
            layout: None,
        })
    }

    /// keyvalue() identifies objects by their offset after the JEntry table.
    pub fn with_offsets(mut self, base: u64, count: usize) -> Self {
        self.layout = Some((base, 4 + 4 * count));
        self
    }

    pub fn read(&mut self) -> Result<Option<(&str, u64)>, Error> {
        let source = self.input.as_ref();
        let input = source[self.position..].trim_start();
        if input == "]" {
            return Ok(None);
        }
        let mut stream = serde_json::Deserializer::from_str(input).into_iter::<&RawValue>();
        let raw = stream.next().ok_or(Error::Syntax)??;
        let tail = input[stream.byte_offset()..].trim_start();
        self.position = match tail.strip_prefix(',') {
            Some(next) if next.trim_start() != "]" => source.len() - next.len(),
            _ if tail == "]" => source.len() - 1,
            _ => return Err(Error::Syntax),
        };
        let mut id = 0;
        if let Some((base, offset)) = &mut self.layout {
            id = *base + offset.next_multiple_of(4) as u64;
            *offset = end_offset(raw, *offset, 1)?;
        }
        Ok(Some((raw.get(), id)))
    }
}
