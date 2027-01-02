// Copyright (c) 2025 OceanBase.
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

//! PostgreSQL JSONB order over borrowed binary documents.

use super::{encode, Error, Node, ARRAY, FALSE, NULL, NUMBER, OBJECT, STRING, TRUE};
use smallvec::SmallVec;
use std::cmp::Ordering;

#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum Kind {
    EmptyRootArray,
    Null,
    String,
    Number,
    Boolean,
    Array,
    Object,
}

#[inline]
fn kind(node: Node<'_>, root: bool) -> Result<Kind, Error> {
    Ok(match node.tag {
        // Only at the root does PG compare [] with a scalar wrapper of length one.
        ARRAY if root && node.count == 0 => Kind::EmptyRootArray,
        NULL => Kind::Null,
        STRING => Kind::String,
        NUMBER => Kind::Number,
        FALSE | TRUE => Kind::Boolean,
        ARRAY => Kind::Array,
        OBJECT => Kind::Object,
        _ => return Err(Error::Syntax),
    })
}

// Normalization has expanded exponents, removed leading zeroes and
// eliminated negative zero. Keep arbitrary precision and ignore scale.
fn number(left: &str, right: &str) -> Ordering {
    fn magnitude(value: &str) -> (usize, &str, &str) {
        let digits = value.trim_start_matches('-');
        let (whole, fraction) = digits.split_once('.').unwrap_or((digits, ""));
        (whole.len(), whole, fraction.trim_end_matches('0'))
    }
    match (left.starts_with('-'), right.starts_with('-')) {
        (true, false) => Ordering::Less,
        (false, true) => Ordering::Greater,
        (true, true) => magnitude(right).cmp(&magnitude(left)),
        (false, false) => magnitude(left).cmp(&magnitude(right)),
    }
}

// jsonb_cmp exposes the first unequal byte difference under C collation.
// A prefix compares by length with a unit result.
fn string(left: &str, right: &str) -> i32 {
    if left == right {
        return 0;
    }
    for (a, b) in left.bytes().zip(right.bytes()) {
        if a != b {
            return i32::from(a) - i32::from(b);
        }
    }
    left.len().cmp(&right.len()) as i32
}

struct Frame<'a> {
    left: Node<'a>,
    right: Node<'a>,
    index: usize,
    object: bool,
}

impl<'a> Node<'a> {
    /// Compare cardinality before contents and keys before their values.
    /// Only the path to the current pair of children occupies stack space.
    pub fn compare(self, other: Self) -> Result<i32, Error> {
        let mut parents = SmallVec::<[Frame; 2]>::new();
        let (mut left, mut right) = (self, other);
        loop {
            let a = kind(left, parents.is_empty())?;
            let b = kind(right, parents.is_empty())?;
            if a != b {
                return Ok(a.cmp(&b) as i32);
            }
            let result = match a {
                Kind::Null | Kind::EmptyRootArray => 0,
                Kind::Boolean => left.tag.cmp(&right.tag) as i32,
                Kind::Number => number(
                    left.scalar()?.ok_or(Error::Syntax)?,
                    right.scalar()?.ok_or(Error::Syntax)?,
                ) as i32,
                Kind::String => string(&left.string()?, &right.string()?),
                Kind::Array | Kind::Object => {
                    let order = left.count().cmp(&right.count());
                    // Identical subtrees need no traversal. A byte mismatch still
                    // needs a semantic comparison (e.g. 1 and 1.00). Bound the
                    // prefix work on deep documents with large common tails.
                    let identical = left.data.len() <= 4096 && left.data == right.data;
                    if order.is_eq() && !identical && left.count() != 0 {
                        if parents.len() >= crate::DEFAULT_MAX_DEPTH as usize {
                            return Err(Error::Depth);
                        }
                        parents.push(Frame {
                            left,
                            right,
                            index: 0,
                            object: a == Kind::Object,
                        });
                    }
                    order as i32
                }
            };
            if result != 0 {
                return Ok(result);
            }
            loop {
                let Some(parent) = parents.last_mut() else {
                    return Ok(0);
                };
                let i = parent.index;
                if i == parent.left.count() {
                    parents.pop();
                    continue;
                }
                if parent.object {
                    let result = string(parent.left.key(i)?, parent.right.key(i)?);
                    if result != 0 {
                        return Ok(result);
                    }
                }
                parent.index += 1;
                left = parent.left.child(i)?;
                right = parent.right.child(i)?;
                break;
            }
        }
    }
}

/// Canonical nonnegative integer digits in numeric order. A literal can
/// be checked once, then compared to each binary item without expanding
/// its number, decoding UTF-8 or converting through a machine integer.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct UnsignedInteger<'a>(usize, &'a [u8]);

impl<'a> UnsignedInteger<'a> {
    #[inline]
    pub fn read(bytes: &'a [u8]) -> Option<Self> {
        (!bytes.is_empty()
            && bytes.len() <= 131_072
            && (bytes.len() == 1 || bytes[0] != b'0')
            && bytes.iter().all(u8::is_ascii_digit))
        .then_some(Self(bytes.len(), bytes))
    }
}

impl<'a> Node<'a> {
    #[inline]
    pub fn unsigned_integer(self) -> Option<UnsignedInteger<'a>> {
        if self.tag == NUMBER {
            UnsignedInteger::read(self.data)
        } else {
            None
        }
    }
}

// Computed operands with exponents or negative zero need the input parser.
fn normalized_decimal(raw: &str) -> bool {
    let digits = raw.strip_prefix('-').unwrap_or(raw);
    let (whole, fraction) = match digits.split_once('.') {
        Some((_, "")) => return false,
        Some(parts) => parts,
        None => (digits, ""),
    };
    !whole.is_empty()
        && whole.len() <= 131_072
        && fraction.len() <= 16_383
        && (whole.len() == 1 || !whole.starts_with('0'))
        && whole.as_bytes().iter().all(u8::is_ascii_digit)
        && fraction.as_bytes().iter().all(u8::is_ascii_digit)
        && !(raw.starts_with("-0") && fraction.bytes().all(|b| b == b'0'))
}

/// Text-only consumers, including array elements, use the same ordering.
pub fn compare(left: &str, right: &str) -> Result<Ordering, Error> {
    if left == right {
        return Ok(Ordering::Equal);
    }
    match (left.as_bytes().first(), right.as_bytes().first()) {
        (Some(b'-' | b'0'..=b'9'), Some(b'-' | b'0'..=b'9')) => {
            if let (Some(a), Some(b)) = (
                UnsignedInteger::read(left.as_bytes()),
                UnsignedInteger::read(right.as_bytes()),
            ) {
                return Ok(a.cmp(&b));
            }
            if normalized_decimal(left) && normalized_decimal(right) {
                return Ok(number(left, right));
            }
        }
        (Some(b'"'), Some(b'"')) => {
            if let (Ok(a), Ok(b)) = (
                crate::postgres::unquote(left),
                crate::postgres::unquote(right),
            ) {
                return Ok(a.cmp(&b));
            }
        }
        _ if matches!((left, right), ("true", "false") | ("false", "true")) => {
            return Ok(left.cmp(right));
        }
        _ => {}
    }
    let left = encode(left)?;
    let right = encode(right)?;
    Ok(Node::root(&left)?.compare(Node::root(&right)?)?.cmp(&0))
}
