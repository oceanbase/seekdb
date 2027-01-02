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

//! One iterative grammar for PostgreSQL JSON validation and JSONB input.
use super::{escape, Error};
use std::borrow::Cow;

#[derive(Clone, Copy)]
enum Expect {
    Value,
    ArrayStart,
    ArrayNext,
    ObjectStart,
    Key,
    Colon,
    ObjectNext,
    End,
}

impl Expect {
    fn label(self) -> &'static str {
        match self {
            Self::Value => "JSON value",
            Self::ArrayStart => r#"array element or "]""#,
            Self::ArrayNext => r#""," or "]""#,
            Self::ObjectStart => r#"string or "}""#,
            Self::Key => "string",
            Self::Colon => r#"":""#,
            Self::ObjectNext => r#""," or "}""#,
            Self::End => "end of input",
        }
    }
}

fn word(b: &u8) -> bool {
    b.is_ascii_alphanumeric() || *b == b'_' || !b.is_ascii()
}

// A malformed exponent, fraction or trailing identifier is reported with
// the preceding number, including the sign and any intervening punctuation.
fn number(bytes: &[u8], mut at: usize) -> (usize, bool) {
    if bytes[at] == b'-' {
        at += 1;
    }
    let digits = |at: &mut usize| {
        let start = *at;
        while bytes.get(*at).is_some_and(u8::is_ascii_digit) {
            *at += 1;
        }
        *at != start
    };
    let mut valid = if bytes.get(at) == Some(&b'0') {
        at += 1;
        true
    } else {
        digits(&mut at)
    };
    if bytes.get(at) == Some(&b'.') {
        at += 1;
        valid &= digits(&mut at);
    }
    if matches!(bytes.get(at), Some(b'e' | b'E')) {
        at += 1;
        if matches!(bytes.get(at), Some(b'+' | b'-')) {
            at += 1;
        }
        valid &= digits(&mut at);
    }
    while bytes.get(at).is_some_and(word) {
        at += 1;
        valid = false;
    }
    (at, valid)
}

/// Containers arrive after their children. A consumer can finish the
/// directory once the count is known without revisiting the input.
pub(super) enum Event<'a> {
    Key(Cow<'a, str>),
    String(Cow<'a, str>),
    Scalar,
    Container { object: bool, count: usize },
}

struct Frame {
    start: usize,
    count: usize,
}

fn token(input: &str, start: usize) -> Result<usize, Error> {
    let bytes = input.as_bytes();
    let mut end = start + 1;
    match bytes[start] {
        b'[' | b']' | b'{' | b'}' | b',' | b':' => return Ok(end),
        b'-' | b'0'..=b'9' => {
            let (next, valid) = number(bytes, start);
            if valid {
                return Ok(next);
            }
            end = next;
        }
        b if word(&b) => {
            while bytes.get(end).is_some_and(word) {
                end += 1;
            }
            if matches!(&input[start..end], "true" | "false" | "null") {
                return Ok(end);
            }
        }
        _ => {}
    }
    Err(Error::Invalid {
        end,
        detail: format!(r#"Token "{}" is invalid."#, &input[start..end]),
    })
}

pub fn syntax_detail(input: &str) -> Option<(usize, String)> {
    match validate_with_budget(input, usize::MAX) {
        Err(Error::Invalid { end, detail }) => Some((end, detail)),
        _ => None,
    }
}

pub fn validate_with_budget(input: &str, bytes: usize) -> Result<(), Error> {
    parse(input, bytes, false, |_, _, _| Ok(()))
}

fn complete(parents: &mut [Frame], bytes: &[u8]) -> Expect {
    match parents.last_mut() {
        None => Expect::End,
        Some(parent) => {
            parent.count += 1;
            if bytes[parent.start] == b'{' {
                Expect::ObjectNext
            } else {
                Expect::ArrayNext
            }
        }
    }
}

/// Each callback receives the event, its depth (root is zero) and original
/// token, including delimiters for a complete object or array.
pub(super) fn parse<'a>(
    input: &'a str,
    budget: usize,
    decode: bool,
    mut emit: impl FnMut(Event<'a>, usize, &'a str) -> Result<(), Error>,
) -> Result<(), Error> {
    use Expect::*;
    let bytes = input.as_bytes();
    let mut at = 0;
    let mut expected = Value;
    let mut parents = Vec::new();
    loop {
        while matches!(bytes.get(at), Some(b' ' | b'\t' | b'\r' | b'\n')) {
            at += 1;
        }
        let Some(&byte) = bytes.get(at) else {
            return if matches!(expected, End) {
                Ok(())
            } else {
                Err(Error::Invalid {
                    end: at,
                    detail: "The input string ended unexpectedly.".into(),
                })
            };
        };
        let (end, string) = if byte == b'"' {
            escape::string(input, at, decode)?
        } else {
            (token(input, at)?, Cow::Borrowed(""))
        };
        expected = match (expected, byte) {
            (ArrayStart | ArrayNext, b']') | (ObjectStart | ObjectNext, b'}') => {
                let Frame { start, count } = parents.pop().ok_or(Error::Syntax)?;
                let object = bytes[start] == b'{';
                emit(
                    Event::Container { object, count },
                    parents.len(),
                    &input[start..end],
                )?;
                complete(&mut parents, bytes)
            }
            (ArrayNext, b',') | (Colon, b':') => Value,
            (ObjectNext, b',') => Key,
            (ObjectStart | Key, b'"') => {
                emit(Event::Key(string), parents.len(), &input[at..end])?;
                Colon
            }
            (Value | ArrayStart, b'[' | b'{') => {
                if parents.len() >= budget / size_of::<Frame>() {
                    return Err(Error::Depth);
                }
                let object = byte == b'{';
                parents.push(Frame {
                    start: at,
                    count: 0,
                });
                if object {
                    ObjectStart
                } else {
                    ArrayStart
                }
            }
            (Value | ArrayStart, b'"') => {
                emit(Event::String(string), parents.len(), &input[at..end])?;
                complete(&mut parents, bytes)
            }
            (Value | ArrayStart, b'-' | b'0'..=b'9' | b't' | b'f' | b'n') => {
                emit(Event::Scalar, parents.len(), &input[at..end])?;
                complete(&mut parents, bytes)
            }
            _ => {
                return Err(Error::Invalid {
                    end,
                    detail: format!(
                        r#"Expected {}, but found "{}"."#,
                        expected.label(),
                        &input[at..end]
                    ),
                })
            }
        };
        at = end;
    }
}
