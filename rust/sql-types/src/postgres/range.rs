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
use std::fmt;

/// Empty precedes every nonempty range. The wider internal limits represent
/// unbounded endpoints without consuming either finite i32 endpoint.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Int4Range(Option<(i64, i64)>);

impl Int4Range {
    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        Self::parse(std::str::from_utf8(bytes).ok()?)
    }

    pub fn parse(input: &str) -> Option<Self> {
        let input = input.trim();
        if input.eq_ignore_ascii_case("empty") {
            return Some(Self(None));
        }
        let mut chars = input.chars();
        let left = chars.next()?;
        let right = chars.next_back()?;
        if !matches!(left, '(' | '[') || !matches!(right, ')' | ']') {
            return None;
        }
        let (lo, hi) = chars.as_str().split_once(',')?;
        let bound = |s: &str, infinite| {
            if s.is_empty() {
                return Some(infinite);
            }
            let s = s.strip_prefix('"').and_then(|v| v.strip_suffix('"')).unwrap_or(s);
            Some(i64::from(s.trim().parse::<i32>().ok()?))
        };
        let mut lo = bound(lo, i64::MIN)?;
        let mut hi = bound(hi, i64::MAX)?;
        if lo > hi {
            return None;
        }
        if lo == hi && (left == '(' || right == ')') {
            return Some(Self(None));
        }
        if left == '(' && lo != i64::MIN {
            lo = i64::from(i32::try_from(lo).ok()?.checked_add(1)?);
        }
        if right == ']' && hi != i64::MAX {
            hi = i64::from(i32::try_from(hi).ok()?.checked_add(1)?);
        }
        Some(Self((lo < hi).then_some((lo, hi))))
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RangeOperator {
    Equal,
    Overlaps,
    Adjacent,
}

impl RangeOperator {
    pub fn from_oid(oid: super::Oid) -> Option<Self> {
        match oid.0 {
            3882 => Some(Self::Equal),
            3888 => Some(Self::Overlaps),
            3897 => Some(Self::Adjacent),
            _ => None,
        }
    }

    pub fn oid(self) -> super::Oid {
        super::Oid(match self {
            Self::Equal => 3882,
            Self::Overlaps => 3888,
            Self::Adjacent => 3897,
        })
    }

    pub fn symbol(self) -> &'static str {
        match self {
            Self::Equal => "=",
            Self::Overlaps => "&&",
            Self::Adjacent => "-|-",
        }
    }
}

/// Two bits per key for PostgreSQL's maximum of 32 index columns.
/// The catalog stores the original operator OIDs in pg_constraint.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RangeExclusion(u64);

impl RangeExclusion {
    pub fn new(ops: &[RangeOperator]) -> Option<Self> {
        if ops.is_empty() || ops.len() > 32 {
            return None;
        }
        Some(Self(ops.iter().rev().fold(0, |bits, op| (bits << 2) | match op {
            RangeOperator::Equal => 1,
            RangeOperator::Overlaps => 2,
            RangeOperator::Adjacent => 3,
        })))
    }

    pub fn operators(self) -> impl Iterator<Item = RangeOperator> {
        let mut bits = self.0;
        std::iter::from_fn(move || {
            let next = match bits & 3 {
                1 => RangeOperator::Equal,
                2 => RangeOperator::Overlaps,
                3 => RangeOperator::Adjacent,
                _ => return None,
            };
            bits >>= 2;
            Some(next)
        })
    }

    pub fn key_count(self) -> usize {
        self.operators().count()
    }

    pub fn split_key(self, key: &[u8]) -> Option<(&[u8], &[u8])> {
        key.split_at_checked(self.key_count() * 17)
    }

    pub fn decode(self, key: &[u8]) -> Option<Vec<Int4Range>> {
        self.split_key(key)?.0.chunks_exact(17).map(Int4Range::read_key).collect()
    }

    pub fn conflicts(self, left: &[u8], right: &[u8]) -> Option<bool> {
        if left.len() < self.key_count() * 17 || right.len() < self.key_count() * 17 {
            return None;
        }
        for ((op, a), b) in self.operators().zip(left.chunks_exact(17)).zip(right.chunks_exact(17)) {
            let (a, b) = (Int4Range::read_key(a)?, Int4Range::read_key(b)?);
            let conflict = match op {
                RangeOperator::Equal => a == b,
                RangeOperator::Overlaps => a.overlaps(b),
                RangeOperator::Adjacent => a.adjacent(b),
            };
            if !conflict {
                return Some(false);
            }
        }
        Some(true)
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

    fn read_key(bytes: &[u8]) -> Option<Self> {
        let decode = |part: &[u8]| Some((u64::from_be_bytes(part.try_into().ok()?) ^ (1 << 63)) as i64);
        match bytes[0] {
            0 => Some(Self(None)),
            1 => Some(Self(Some((decode(&bytes[1..9])?, decode(&bytes[9..])?)))),
            _ => None,
        }
    }
}
