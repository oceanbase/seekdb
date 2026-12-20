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

//! Recover the PostgreSQL token and grammar expectation on a failed JSON
//! input conversion. The normal input path remains in the JSON reader.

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

fn token(input: &str, start: usize) -> Result<usize, (usize, String)> {
    let bytes = input.as_bytes();
    let mut end = start + 1;
    match bytes[start] {
        b'[' | b']' | b'{' | b'}' | b',' | b':' => return Ok(end),
        b'"' => {
            while let Some(&byte) = bytes.get(end) {
                match byte {
                    b'"' => return Ok(end + 1),
                    0..=31 => {
                        return Err((
                            end,
                            format!("Character with value 0x{byte:02x} must be escaped."),
                        ))
                    }
                    b'\\' => {
                        end += 1;
                        let Some(escape) = input[end..].chars().next() else {
                            break;
                        };
                        end += escape.len_utf8();
                        if !matches!(escape, '"' | '\\' | '/' | 'b' | 'f' | 'n' | 'r' | 't' | 'u') {
                            return Err((
                                end,
                                format!(r#"Escape sequence "\{escape}" is invalid."#),
                            ));
                        }
                    }
                    _ => end += 1,
                }
            }
        }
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
    Err((
        end,
        format!(r#"Token "{}" is invalid."#, &input[start..end]),
    ))
}

/// The byte after the offending token (before an unescaped control character)
/// and the corresponding DETAIL. Use an explicit stack even on malformed input.
pub fn syntax_detail(input: &str) -> Option<(usize, String)> {
    walk(input, usize::MAX).ok().flatten()
}

/// Charge one borrowed opening token for each unfinished container. Avoid
/// walking inputs too short to exhaust even a stack of only opening tokens.
pub fn exceeds_stack_budget(input: &str, bytes: usize) -> bool {
    let frames = bytes / size_of::<&str>();
    input.len() > frames && walk(input, frames).is_err()
}

struct StackLimit;

fn after(parents: &[&str]) -> Expect {
    match parents.last() {
        Some(&"[") => Expect::ArrayNext,
        Some(_) => Expect::ObjectNext,
        None => Expect::End,
    }
}

fn walk(input: &str, frames: usize) -> Result<Option<(usize, String)>, StackLimit> {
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
            return Ok((!matches!(expected, End))
                .then(|| (at, "The input string ended unexpectedly.".into())));
        };
        let end = match token(input, at) {
            Ok(end) => end,
            Err(error) => return Ok(Some(error)),
        };
        expected = match (expected, byte) {
            (ArrayStart | ArrayNext, b']') | (ObjectStart | ObjectNext, b'}') => {
                parents.pop();
                after(&parents)
            }
            (ArrayNext, b',') | (Colon, b':') => Value,
            (ObjectNext, b',') => Key,
            (ObjectStart | Key, b'"') => Colon,
            (Value | ArrayStart, b'[' | b'{') => {
                if parents.len() == frames {
                    return Err(StackLimit);
                }
                parents.push(&input[at..end]);
                if byte == b'[' {
                    ArrayStart
                } else {
                    ObjectStart
                }
            }
            (Value | ArrayStart, b'"' | b'-' | b'0'..=b'9' | b't' | b'f' | b'n') => after(&parents),
            _ => {
                return Ok(Some((
                    end,
                    format!(
                        r#"Expected {}, but found "{}"."#,
                        expected.label(),
                        &input[at..end]
                    ),
                )))
            }
        };
        at = end;
    }
}
