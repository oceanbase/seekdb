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

use super::{
    jsonb::{self, Node},
    Error,
};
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

fn kind(node: Node<'_>, root: bool) -> Kind {
    match node.kind() {
        // Only at the root does PG compare [] with a scalar wrapper of length one.
        "array" if root && node.count() == 0 => Kind::EmptyRootArray,
        "null" => Kind::Null,
        "string" => Kind::String,
        "number" => Kind::Number,
        "boolean" => Kind::Boolean,
        "array" => Kind::Array,
        _ => Kind::Object,
    }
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
            let a = kind(left, parents.is_empty());
            let b = kind(right, parents.is_empty());
            if a != b {
                return Ok(a.cmp(&b) as i32);
            }
            let result = match a {
                Kind::Null | Kind::EmptyRootArray => 0,
                Kind::Boolean => left.scalar()?.cmp(&right.scalar()?) as i32,
                Kind::Number => number(
                    left.scalar()?.ok_or(Error::Syntax)?,
                    right.scalar()?.ok_or(Error::Syntax)?,
                ) as i32,
                Kind::String => string(&left.string()?, &right.string()?),
                Kind::Array | Kind::Object => {
                    let order = left.count().cmp(&right.count());
                    if order.is_eq() && left.count() != 0 {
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

/// Text-only consumers, including array elements, use the same ordering.
pub fn compare(left: &str, right: &str) -> Result<Ordering, Error> {
    if left == right {
        return Ok(Ordering::Equal);
    }
    let left = jsonb::encode(left)?;
    let right = jsonb::encode(right)?;
    Ok(Node::root(&left)?.compare(Node::root(&right)?)?.cmp(&0))
}
