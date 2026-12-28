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

//! Decode a validated JSON string a scalar at a time. Offset computation
//! and name comparisons must not allocate a copy of the complete token.
use super::Error;

pub struct StringCursor<'a> {
    chars: std::str::Chars<'a>,
    remaining: usize,
}

impl<'a> StringCursor<'a> {
    pub fn new(raw: &'a str) -> Result<Self, Error> {
        let inner = raw
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .ok_or(Error::Syntax)?;
        Ok(Self {
            chars: inner.chars(),
            remaining: 2048,
        })
    }

    pub fn remaining_bytes(&self) -> usize {
        self.chars.as_str().len()
    }

    pub fn read<E: From<Error>>(
        &mut self,
        check: &mut impl FnMut(usize) -> Result<(), E>,
    ) -> Result<Option<char>, E> {
        let before = self.chars.as_str().len();
        let Some(c) = self.chars.next() else {
            return Ok(None);
        };
        let ch = if c == '\\' { self.escape()? } else { c };
        self.remaining = self
            .remaining
            .saturating_sub(before - self.chars.as_str().len());
        if self.remaining == 0 {
            check(2048)?;
            self.remaining = 2048;
        }
        Ok(Some(ch))
    }

    fn escape(&mut self) -> Result<char, Error> {
        match self.chars.next().ok_or(Error::Syntax)? {
            c @ ('"' | '\\' | '/') => Ok(c),
            'n' => Ok('\n'),
            'r' => Ok('\r'),
            't' => Ok('\t'),
            'b' => Ok('\x08'),
            'f' => Ok('\x0c'),
            'u' => {
                let first = self.unit()?;
                let second = if (0xd800..=0xdbff).contains(&first) {
                    if self.chars.next() != Some('\\') || self.chars.next() != Some('u') {
                        return Err(Error::Syntax);
                    }
                    Some(self.unit()?)
                } else {
                    None
                };
                char::decode_utf16(std::iter::once(first).chain(second))
                    .next()
                    .and_then(Result::ok)
                    .ok_or(Error::Syntax)
            }
            _ => Err(Error::Syntax),
        }
    }

    fn unit(&mut self) -> Result<u16, Error> {
        let mut unit = 0;
        for _ in 0..4 {
            let digit = self
                .chars
                .next()
                .and_then(|c| c.to_digit(16))
                .ok_or(Error::Syntax)?;
            unit = unit * 16 + digit as u16;
        }
        Ok(unit)
    }
}

pub(super) fn decoded_len<E: From<Error>>(
    raw: &str,
    check: &mut impl FnMut(usize) -> Result<(), E>,
) -> Result<usize, E> {
    let mut chars = StringCursor::new(raw)?;
    let mut len = 0;
    while let Some(c) = chars.read(check)? {
        len += c.len_utf8();
    }
    Ok(len)
}
