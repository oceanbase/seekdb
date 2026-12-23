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

//! PostgreSQL ordering for normalized jsonb text.

use super::{Deserializer, Error, ObjectFields, RawValue};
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

fn kind(raw: &str, depth: u32) -> Result<Kind, Error> {
    match raw.as_bytes().first() {
        // PostgreSQL wraps a top-level scalar in a one-element array.
        // The element count makes [] precede even null at the root.
        Some(b'[') if depth == 0 && raw == "[]" => Ok(Kind::EmptyRootArray),
        Some(b'n') => Ok(Kind::Null),
        Some(b'"') => Ok(Kind::String),
        Some(b'-' | b'0'..=b'9') => Ok(Kind::Number),
        Some(b't' | b'f') => Ok(Kind::Boolean),
        Some(b'[') => Ok(Kind::Array),
        Some(b'{') => Ok(Kind::Object),
        _ => Err(Error::Syntax),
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

/// Both inputs must have been normalized as jsonb, including object key order.
pub fn compare(left: &str, right: &str) -> Result<Ordering, Error> {
    compare_at(left, right, 0)
}

fn compare_at(left: &str, right: &str, depth: u32) -> Result<Ordering, Error> {
    if depth > crate::DEFAULT_MAX_DEPTH {
        return Err(Error::Depth);
    }
    if left == right {
        return Ok(Ordering::Equal);
    }
    let a = kind(left, depth)?;
    let b = kind(right, depth)?;
    if a != b {
        return Ok(a.cmp(&b));
    }
    Ok(match a {
        Kind::EmptyRootArray | Kind::Null => Ordering::Equal,
        Kind::Boolean => left.cmp(right),
        Kind::String => serde_json::from_str::<String>(left)?.cmp(&serde_json::from_str(right)?),
        Kind::Number => number(left, right),
        Kind::Array => {
            let a: Vec<&RawValue> = serde_json::from_str(left)?;
            let b: Vec<&RawValue> = serde_json::from_str(right)?;
            let mut order = a.len().cmp(&b.len());
            for (x, y) in a.into_iter().zip(b) {
                if !order.is_eq() {
                    break;
                }
                order = compare_at(x.get(), y.get(), depth + 1)?;
            }
            order
        }
        Kind::Object => {
            let a = serde_json::Deserializer::from_str(left).deserialize_map(ObjectFields)?;
            let b = serde_json::Deserializer::from_str(right).deserialize_map(ObjectFields)?;
            let mut order = a.len().cmp(&b.len());
            for ((k, x), (l, y)) in a.into_iter().zip(b) {
                if !order.is_eq() {
                    break;
                }
                order = k.cmp(&l);
                if !order.is_eq() {
                    break;
                }
                order = compare_at(x.get(), y.get(), depth + 1)?;
            }
            order
        }
    })
}
