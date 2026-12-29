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

//! PostgreSQL range literals and discrete integer range normalization.
use std::fmt;

/// Unquoted bound text. An absent bound means infinity, while an empty
/// quoted bound is a value for the subtype's input routine.
pub struct RangeLiteral {
    pub lower: Option<Vec<u8>>,
    pub upper: Option<Vec<u8>>,
    pub flags: [u8; 2],
}

impl RangeLiteral {
    /// The keyword `empty` represents an empty range with no bounds.
    pub fn parse(input: &str) -> Result<Option<Self>, &'static str> {
        let input = input.trim_ascii().as_bytes();
        if input.get(..5).is_some_and(|s| s.eq_ignore_ascii_case(b"empty")) {
            return if input.len() == 5 {
                Ok(None)
            } else {
                Err("Junk after \"empty\" key word.")
            };
        }
        let mut chars = input.iter().copied().peekable();
        let Some(left @ (b'[' | b'(')) = chars.next() else {
            return Err("Missing left parenthesis or bracket.");
        };
        const END: &str = "Unexpected end of input.";
        let lower = super::record::parse_field(&mut chars, b",)]").map_err(|_| END)?;
        if chars.next().ok_or(END)? != b',' {
            return Err("Missing comma after lower bound.");
        }
        let upper = super::record::parse_field(&mut chars, b",)]").map_err(|_| END)?;
        let right @ (b']' | b')') = chars.next().ok_or(END)? else {
            return Err("Too many commas.");
        };
        if chars.next().is_some() {
            return Err("Junk after right parenthesis or bracket.");
        }
        Ok(Some(Self { lower, upper, flags: [left, right] }))
    }
}

/// Empty precedes every nonempty range. The wider internal limits represent
/// unbounded endpoints without consuming either finite i32 endpoint.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Int4Range(Option<(i64, i64)>);

#[derive(Clone, Copy, Debug)]
pub enum Int4RangeError {
    Syntax,
    Reversed,
    Overflow,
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
        use Int4RangeError::{Overflow, Syntax};
        let input = input.trim_ascii();
        if input.eq_ignore_ascii_case("empty") {
            return Ok(Self::EMPTY);
        }
        let mut chars = input.chars();
        let left = chars.next().ok_or(Syntax)?;
        let right = chars.next_back().ok_or(Syntax)?;
        if !matches!(left, '(' | '[') || !matches!(right, ')' | ']') {
            return Err(Syntax);
        }
        let (lo, hi) = chars.as_str().split_once(',').ok_or(Syntax)?;
        let bound = |s: &str| {
            if s.is_empty() {
                return Ok(None);
            }
            let s = s.strip_prefix('"').and_then(|v| v.strip_suffix('"')).unwrap_or(s);
            let n = super::integer::signed(s).map_err(|e| match e {
                super::integer::IntegerError::Range => Overflow,
                super::integer::IntegerError::Syntax => Syntax,
            })?;
            i32::try_from(n).map(Some).map_err(|_| Overflow)
        };
        Self::from_bounds(bound(lo)?, bound(hi)?, left == '[', right == ']')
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
