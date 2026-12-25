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

//! Structural containment on normalized jsonb. Scalars retain their canonical
//! JSON spelling, except that numeric comparison ignores fractional scale.
use super::{BTreeMap, Error, RawValue};

#[derive(PartialEq)]
pub(super) enum Item<'a> {
    Scalar(&'a str),
    Object(BTreeMap<String, Self>),
    Array(Vec<Self>),
}

impl<'a> Item<'a> {
    pub(super) fn parse(value: &'a RawValue, depth: u32) -> Result<Self, Error> {
        Self::parse_value(value, depth, false)
    }

    pub(super) fn parse_value(
        value: &'a RawValue,
        depth: u32,
        preserve_scale: bool,
    ) -> Result<Self, Error> {
        if depth > crate::DEFAULT_MAX_DEPTH {
            return Err(Error::Depth);
        }
        let raw = value.get();
        match raw.as_bytes()[0] {
            b'{' => {
                let fields: BTreeMap<String, &RawValue> = serde_json::from_str(raw)?;
                Ok(Self::Object(
                    fields
                        .into_iter()
                        .map(|(k, v)| Ok((k, Self::parse_value(v, depth + 1, preserve_scale)?)))
                        .collect::<Result<_, Error>>()?,
                ))
            }
            b'[' => {
                let elements: Vec<&RawValue> = serde_json::from_str(raw)?;
                Ok(Self::Array(
                    elements
                        .into_iter()
                        .map(|v| Self::parse_value(v, depth + 1, preserve_scale))
                        .collect::<Result<_, _>>()?,
                ))
            }
            b'-' | b'0'..=b'9' if !preserve_scale && raw.contains('.') => Ok(Self::Scalar(
                raw.trim_end_matches('0').trim_end_matches('.'),
            )),
            _ => Ok(Self::Scalar(raw)),
        }
    }

    pub(super) fn write_json(&self, out: &mut String) -> Result<(), Error> {
        match self {
            Self::Scalar(value) => out.push_str(value),
            Self::Array(values) => {
                out.push('[');
                for (i, value) in values.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    value.write_json(out)?;
                }
                out.push(']');
            }
            Self::Object(fields) => {
                let mut ordered = fields.iter().collect::<Vec<_>>();
                ordered.sort_by_key(|(key, _)| key.len());
                out.push('{');
                for (i, (key, value)) in ordered.into_iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    super::quoted(key, out)?;
                    out.push_str(": ");
                    value.write_json(out)?;
                }
                out.push('}');
            }
        }
        Ok(())
    }

    fn contains(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Scalar(a), Self::Scalar(b)) => a == b,
            (Self::Object(a), Self::Object(b)) => b
                .iter()
                .all(|(k, value)| a.get(k).is_some_and(|item| item.contains(value))),
            (Self::Array(a), Self::Array(b)) => b
                .iter()
                .all(|value| a.iter().any(|item| item.contains(value))),
            _ => false,
        }
    }
}

/// Compare normalized jsonb values. Unlike containment, array order and
/// multiplicity matter, including for arrays nested within objects.
pub fn equal(left: &str, right: &str) -> Result<bool, Error> {
    if left == right {
        return Ok(true);
    }
    Ok(Item::parse(serde_json::from_str(left)?, 0)? == Item::parse(serde_json::from_str(right)?, 0)?)
}

pub fn contains(document: &str, query: &str) -> Result<bool, Error> {
    let left = Item::parse(serde_json::from_str(document)?, 0)?;
    let right = Item::parse(serde_json::from_str(query)?, 0)?;
    // Only the outermost array can directly contain a scalar query.
    Ok(match (&left, &right) {
        (Item::Array(items), Item::Scalar(_)) => items.iter().any(|item| item.contains(&right)),
        _ => left.contains(&right),
    })
}

/// Stable per-path fingerprints for an inverted index. Array order, duplicate
/// values and nesting may collapse to the same key. Every candidate must be
/// rechecked with contains(), including after a hash collision.
pub fn path_keys(document: &str) -> Result<Vec<i32>, Error> {
    fn hash(mut state: u32, bytes: &[u8]) -> u32 {
        for &byte in bytes {
            state = (state ^ u32::from(byte)).wrapping_mul(16777619);
        }
        state
    }
    fn visit(item: &Item<'_>, path: u32, keys: &mut Vec<i32>) {
        match item {
            Item::Scalar(text) => keys.push(hash(path, text.as_bytes()) as i32),
            Item::Array(items) => {
                for value in items {
                    visit(value, path, keys);
                }
            }
            Item::Object(fields) => {
                for (key, value) in fields {
                    // Decoded jsonb object keys cannot contain NUL.
                    let child = hash(hash(path, key.as_bytes()), &[0]);
                    visit(value, child, keys);
                }
            }
        }
    }

    let mut keys = Vec::new();
    visit(
        &Item::parse(serde_json::from_str(document)?, 0)?,
        2166136261,
        &mut keys,
    );
    keys.sort_unstable();
    keys.dedup();
    Ok(keys)
}

/// Default GIN entries are independent of the path. Object keys and string
/// values share an entry, so existence probes also find string array members.
/// The heap recheck disambiguates keys, values and nesting.
pub fn entries(document: &str) -> Result<Vec<String>, Error> {
    fn visit(item: &Item<'_>, keys: &mut std::collections::BTreeSet<String>) -> Result<(), Error> {
        match item {
            Item::Scalar(text) => {
                keys.insert((*text).to_owned());
            }
            Item::Array(items) => {
                for value in items {
                    visit(value, keys)?;
                }
            }
            Item::Object(fields) => {
                for (key, value) in fields {
                    keys.insert(serde_json::to_string(key)?);
                    visit(value, keys)?;
                }
            }
        }
        Ok(())
    }
    let mut keys = std::collections::BTreeSet::new();
    visit(&Item::parse(serde_json::from_str(document)?, 0)?, &mut keys)?;
    Ok(keys.into_iter().collect())
}
