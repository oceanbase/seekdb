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

//! PostgreSQL discrete integer ranges use inclusive lower and exclusive upper bounds.
use super::integer::{self, IntegerError};
use std::{borrow::Cow, fmt};

/// Empty precedes every nonempty range. The wider internal limits represent
/// unbounded endpoints without consuming either finite i32 endpoint.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Int4Range(Option<(i64, i64)>);

#[derive(Clone, Debug)]
pub enum Int4RangeError {
    Syntax { input: String, detail: &'static str },
    Bound { value: String, reason: IntegerError },
    Reversed,
    Overflow,
}

// Stop at the first unquoted delimiter. Only allocate if a quote or escape
// needs decoding. An unquoted empty endpoint is unbounded, while "" must
// still go through the integer input function.
fn endpoint(input: &str) -> Option<(Option<Cow<'_, str>>, char, &str)> {
    let mut quoted = false;
    let mut output = String::new();
    let mut start = 0;
    let mut chars = input.char_indices().peekable();
    while let Some((index, ch)) = chars.next() {
        match ch {
            ',' | ')' | ']' if !quoted => {
                let value = if index == 0 {
                    None
                } else if start == 0 {
                    Some(Cow::Borrowed(&input[..index]))
                } else {
                    output.push_str(&input[start..index]);
                    Some(Cow::Owned(output))
                };
                return Some((value, ch, &input[index + 1..]));
            }
            '"' | '\\' => {
                output.push_str(&input[start..index]);
                if ch == '\\' {
                    let (_, escaped) = chars.next()?;
                    output.push(escaped);
                    start = index + 1 + escaped.len_utf8();
                } else if quoted && chars.next_if(|(_, c)| *c == '"').is_some() {
                    output.push('"');
                    start = index + 2;
                } else {
                    quoted = !quoted;
                    start = index + 1;
                }
            }
            _ => {}
        }
    }
    None
}

fn parse_bound(bound: Option<Cow<'_, str>>) -> Result<Option<i32>, Int4RangeError> {
    let Some(value) = bound else { return Ok(None) };
    integer::signed(&value)
        .and_then(|n| i32::try_from(n).map_err(|_| IntegerError::Range))
        .map(Some)
        .map_err(|reason| Int4RangeError::Bound { value: value.into_owned(), reason })
}

impl Int4Range {
    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        Self::parse(std::str::from_utf8(bytes).ok()?)
    }

    pub const EMPTY: Self = Self(None);

    pub fn parse(input: &str) -> Option<Self> {
        Self::try_parse(input).ok()
    }

    pub fn try_parse(input: &str) -> Result<Self, Int4RangeError> {
        let malformed = |detail| Int4RangeError::Syntax { input: input.to_owned(), detail };
        let raw = input.trim_ascii();
        if raw.get(..5).is_some_and(|word| word.eq_ignore_ascii_case("empty")) {
            return if raw.len() == 5 { Ok(Self::EMPTY) } else {
                Err(malformed(r#"Junk after "empty" key word."#))
            };
        }
        let Some(left @ (b'(' | b'[')) = raw.as_bytes().first().copied() else {
            return Err(malformed("Missing left parenthesis or bracket."));
        };
        let end = || malformed("Unexpected end of input.");
        let (lo, comma, rest) = endpoint(&raw[1..]).ok_or_else(end)?;
        if comma != ',' {
            return Err(malformed("Missing comma after lower bound."));
        }
        let (hi, right, rest) = endpoint(rest).ok_or_else(end)?;
        if right == ',' {
            return Err(malformed("Too many commas."));
        }
        if !rest.is_empty() {
            return Err(malformed("Junk after right parenthesis or bracket."));
        }
        Self::from_bounds(parse_bound(lo)?, parse_bound(hi)?, left == b'[', right == ']')
    }

    pub fn from_bounds(
        lo: Option<i32>, hi: Option<i32>, lower_inclusive: bool, upper_inclusive: bool,
    ) -> Result<Self, Int4RangeError> {
        let mut lo = lo.map_or(i64::MIN, i64::from);
        let mut hi = hi.map_or(i64::MAX, i64::from);
        if lo > hi {
            return Err(Int4RangeError::Reversed);
        }
        if lo == hi && (!lower_inclusive || !upper_inclusive) {
            return Ok(Self::EMPTY);
        }
        let next = |n: i64| {
            i32::try_from(n + 1).map(i64::from).map_err(|_| Int4RangeError::Overflow)
        };
        if !lower_inclusive && lo != i64::MIN {
            lo = next(lo)?;
        }
        if upper_inclusive && hi != i64::MAX {
            hi = next(hi)?;
        }
        Ok(Self((lo < hi).then_some((lo, hi))))
    }

    pub fn bounds(self) -> Option<(Option<i32>, Option<i32>)> {
        self.0.map(|(lo, hi)| (i32::try_from(lo).ok(), i32::try_from(hi).ok()))
    }

    pub fn overlaps(self, other: Self) -> bool {
        matches!((self.0, other.0), (Some((a, b)), Some((c, d))) if a < d && c < b)
    }

    pub fn adjacent(self, other: Self) -> bool {
        matches!((self.0, other.0), (Some((a, b)), Some((c, d))) if b == c || d == a)
    }
}

impl fmt::Display for Int4Range {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Some((lo, hi)) = self.0 else { return f.write_str("empty") };
        if lo == i64::MIN {
            f.write_str("(,")?;
        } else {
            write!(f, "[{lo},")?;
        }
        if hi != i64::MAX {
            write!(f, "{hi}")?;
        }
        f.write_str(")")
    }
}

impl Int4Range {
    pub fn append_key(self, key: &mut Vec<u8>) {
        key.push(u8::from(self.0.is_some()));
        let (lo, hi) = self.0.unwrap_or_default();
        for value in [lo, hi] {
            key.extend_from_slice(&((value as u64) ^ (1 << 63)).to_be_bytes());
        }
    }

    pub(super) fn read_key(bytes: &[u8]) -> Option<Self> {
        let decode = |part: &[u8]| Some((u64::from_be_bytes(part.try_into().ok()?) ^ (1 << 63)) as i64);
        match bytes[0] {
            0 => Some(Self(None)),
            1 => Some(Self(Some((decode(&bytes[1..9])?, decode(&bytes[9..])?)))),
            _ => None,
        }
    }
}

/// User-defined integer ranges have no implicit successor function.
/// Preserve their bounds instead of applying int4range canonicalization.
pub fn make_integer_range(lo: Option<i64>, hi: Option<i64>, flags: &[u8]) -> Result<String, &'static str> {
    if !matches!(flags, [b'[' | b'(', b']' | b')']) {
        return Err("invalid range bound flags");
    }
    if let (Some(a), Some(b)) = (lo, hi) {
        if a > b { return Err("range lower bound must be less than or equal to range upper bound"); }
        if a == b && flags != b"[]" { return Ok("empty".into()); }
    }
    let start = if lo.is_none() { '(' } else { flags[0] as char };
    let end = if hi.is_none() { ')' } else { flags[1] as char };
    let value = |n: Option<i64>| n.map(|i| i.to_string()).unwrap_or_default();
    Ok(format!("{start}{},{}{end}", value(lo), value(hi)))
}

pub fn range_bounds(input: &str) -> Option<(Option<i32>, Option<i32>, [u8; 2])> {
    let [left @ (b'[' | b'('), body @ .., right @ (b']' | b')')] = input.as_bytes() else { return None };
    let (lo, hi) = std::str::from_utf8(body).ok()?.split_once(',')?;
    let bound = |s: &str| if s.is_empty() { Some(None) } else { s.trim().parse::<i32>().ok().map(Some) };
    Some((bound(lo)?, bound(hi)?, [*left, *right]))
}
