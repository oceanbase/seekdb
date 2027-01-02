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

//! Assemble the versioned image from parser events. At a closing delimiter
//! the child count and sorted key order become known. Link the new directory
//! ahead of its already encoded children, then copy each live piece just once.
//! No subtree has to be moved for each of its ancestors.
use super::{
    size, Error, ARRAY, FALSE, NULL, NUMBER, OBJECT, SIZED_CONTAINER, STRING, TRUE, VERSION,
};
use crate::postgres::{
    quoted,
    syntax::{self, Event},
    write_number,
};
use smallvec::SmallVec;
use std::borrow::Cow;

pub fn encode(input: &str) -> Result<Vec<u8>, Error> {
    encode_with_budget(input, usize::MAX)
}

pub fn encode_with_budget(input: &str, budget: usize) -> Result<Vec<u8>, Error> {
    let mut builder = Builder::default();
    syntax::parse(input, budget, true, |event, _, raw| {
        builder.emit(event, raw)
    })?;
    builder.finish()
}

/// Typed inputs whose JSON spelling requires no session-specific conversion.
pub enum Scalar<'a> {
    Null,
    Boolean(bool),
    Integer(i64),
    Text(&'a str),
}

/// Feed decoded SQL scalars into the same directory builder as JSON input.
/// Object keys are decoded text. All values, including shadowed duplicates,
/// are checked before the directory selects the last value for each key.
#[derive(Default)]
pub struct ScalarBuilder<'a>(Builder<'a>);

impl<'a> ScalarBuilder<'a> {
    pub fn push(&mut self, key: Option<&'a str>, value: Scalar<'a>) -> Result<(), Error> {
        use std::io::Write;
        let b = &mut self.0;
        if b.bytes.is_empty() {
            b.bytes.reserve(32);
        }
        if let Some(key) = key {
            if key.contains('\0') {
                return Err(Error::NullCharacter);
            }
            b.keys.push(Cow::Borrowed(key));
        }
        match value {
            Scalar::Null => b.bytes.push(NULL),
            Scalar::Boolean(flag) => b.bytes.push(if flag { TRUE } else { FALSE }),
            Scalar::Integer(n) => {
                b.bytes.push(NUMBER);
                write!(b.bytes, "{n}").map_err(|_| Error::NumberRange)?;
            }
            Scalar::Text(text) => {
                b.scratch.clear();
                quoted(text, &mut b.scratch)?;
                b.bytes.push(STRING);
                b.bytes.extend_from_slice(b.scratch.as_bytes());
            }
        }
        b.seal();
        Ok(())
    }

    pub fn finish(mut self, object: bool) -> Result<Vec<u8>, Error> {
        let count = self.0.values.len();
        if self.0.keys.len() != if object { count } else { 0 } {
            return Err(Error::Syntax);
        }
        self.0.close(object, count)?;
        self.0.finish()
    }
}

struct Piece {
    end: usize,
    next: usize,
}

#[derive(Clone, Copy)]
struct Chain {
    first: usize,
    last: usize,
    len: usize,
    text_len: usize,
}

#[derive(Default)]
struct Builder<'a> {
    bytes: Vec<u8>,
    pieces: Vec<Piece>,
    values: Vec<Chain>,
    // Small objects keep keys and their sort workspace inline.
    keys: SmallVec<[Cow<'a, str>; 4]>,
    fields: SmallVec<[(Cow<'a, str>, Chain); 4]>,
    scratch: String,
}

impl<'a> Builder<'a> {
    fn emit(&mut self, event: Event<'a>, raw: &str) -> Result<(), Error> {
        match event {
            Event::Key(key) => self.keys.push(key),
            Event::Container { object, count } => self.close(object, count)?,
            Event::String(s) => {
                self.bytes.push(STRING);
                if let Cow::Borrowed(raw) = s {
                    // The lexer borrows the contents only when no escapes occur.
                    self.bytes.push(b'"');
                    self.bytes.extend_from_slice(raw.as_bytes());
                    self.bytes.push(b'"');
                } else {
                    self.scratch.clear();
                    quoted(&s, &mut self.scratch)?;
                    self.bytes.extend_from_slice(self.scratch.as_bytes());
                }
                self.seal();
            }
            Event::Scalar => {
                match raw {
                    "null" => self.bytes.push(NULL),
                    "true" => self.bytes.push(TRUE),
                    "false" => self.bytes.push(FALSE),
                    _ => {
                        self.bytes.push(NUMBER);
                        // The lexer has already rejected leading zeroes and
                        // bare signs. Only negative zero needs normalization
                        // for a short integer. Keep Numeric's full range and
                        // scale checks for longer or non-integral spellings.
                        let digits = raw.strip_prefix('-').unwrap_or(raw);
                        if digits.len() <= 20 && digits.as_bytes().iter().all(u8::is_ascii_digit) {
                            let integer = if raw == "-0" { "0" } else { raw };
                            self.bytes.extend_from_slice(integer.as_bytes());
                        } else {
                            self.scratch.clear();
                            write_number(raw, &mut self.scratch)?;
                            self.bytes.extend_from_slice(self.scratch.as_bytes());
                        }
                    }
                }
                self.seal();
            }
        }
        Ok(())
    }

    fn piece(&mut self) -> Chain {
        let first = self.pieces.len();
        let end = self.bytes.len();
        let len = end - self.pieces.last().map_or(0, |p| p.end);
        self.pieces.push(Piece {
            end,
            next: usize::MAX,
        });
        Chain {
            first,
            last: first,
            len,
            text_len: 0,
        }
    }

    fn seal(&mut self) {
        let mut chain = self.piece();
        chain.text_len = match self.bytes[self.bytes.len() - chain.len] {
            NULL | TRUE => 4,
            FALSE => 5,
            _ => chain.len - 1,
        };
        self.values.push(chain);
    }

    fn close(&mut self, object: bool, count: usize) -> Result<(), Error> {
        let start = self.values.len() - count;
        let mut offset = 0;
        let mut text_len = 2;
        if object {
            let keys = self.keys.drain(self.keys.len() - count..);
            self.fields.extend(keys.zip(self.values.drain(start..)));
            // Keep the last spelling of a duplicate after validating every
            // value. Piece indices increase in input order for siblings.
            self.fields.sort_unstable_by(|(a, x), (b, y)| {
                (a.len(), a)
                    .cmp(&(b.len(), b))
                    .then_with(|| y.first.cmp(&x.first))
            });
            self.fields.dedup_by(|a, b| a.0 == b.0);
            self.bytes.push(OBJECT);
            self.bytes.extend_from_slice(&size(self.fields.len())?);
            for (key, value) in &self.fields {
                offset += key.len();
                text_len += crate::postgres::escape::quoted_len(key) + 2;
                self.bytes.extend_from_slice(&size(offset)?);
                self.values.push(*value);
            }
        } else {
            self.bytes.push(ARRAY);
            self.bytes.extend_from_slice(&size(count)?);
        }
        for child in &self.values[start..] {
            offset += child.len;
            text_len += child.text_len;
            self.bytes.extend_from_slice(&size(offset)?);
        }
        let children = self.values.len() - start;
        text_len += children.saturating_sub(1) * 2;
        if children >= SIZED_CONTAINER {
            self.bytes.extend_from_slice(&size(text_len)?);
        }
        if object {
            for (key, _) in self.fields.drain(..) {
                self.bytes.extend_from_slice(key.as_bytes());
            }
        }
        let mut chain = self.piece();
        chain.text_len = text_len;
        for child in self.values.drain(start..) {
            self.pieces[chain.last].next = child.first;
            chain.last = child.last;
            chain.len += child.len;
        }
        self.values.push(chain);
        Ok(())
    }

    fn finish(&self) -> Result<Vec<u8>, Error> {
        let [root] = self.values.as_slice() else {
            return Err(Error::Syntax);
        };
        let mut out = Vec::with_capacity(root.len + 1);
        out.push(VERSION);
        let mut index = root.first;
        loop {
            let start = if index == 0 {
                0
            } else {
                self.pieces[index - 1].end
            };
            let piece = &self.pieces[index];
            out.extend_from_slice(&self.bytes[start..piece.end]);
            if index == root.last {
                break;
            }
            index = piece.next;
        }
        Ok(out)
    }
}
