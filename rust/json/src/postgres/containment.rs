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
use super::{syntax::{self, Event}, BTreeMap, Error};

#[derive(PartialEq)]
pub(super) enum Item<'a> {
    Scalar(&'a str),
    Object(BTreeMap<String, Self>),
    Array(Vec<Self>),
}

impl<'a> Item<'a> {
    fn parse(input: &'a str) -> Result<Self, Error> {
        let mut values = Vec::new();
        let mut keys = Vec::new();
        syntax::parse(input, usize::MAX, true, |event, depth, raw| {
            // The index visitor and containment comparison still recurse.
            if depth > crate::DEFAULT_MAX_DEPTH as usize {
                return Err(Error::Depth);
            }
            let value = match event {
                Event::Key(key) => {
                    keys.push(key.into_owned());
                    return Ok(());
                }
                Event::Container {object, count} => {
                    let children = values.drain(values.len() - count..);
                    if object {
                        let names = keys.drain(keys.len() - count..);
                        Self::Object(names.zip(children).collect())
                    } else {
                        Self::Array(children.collect())
                    }
                }
                Event::Scalar if raw.contains('.') =>
                    Self::Scalar(raw.trim_end_matches('0').trim_end_matches('.')),
                _ => Self::Scalar(raw),
            };
            values.push(value);
            Ok(())
        })?;
        values.pop().ok_or(Error::Syntax)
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
    Ok(Item::parse(left)? == Item::parse(right)?)
}

pub fn contains(document: &str, query: &str) -> Result<bool, Error> {
    let left = Item::parse(document)?;
    let right = Item::parse(query)?;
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
        &Item::parse(document)?,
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
                    keys.insert(super::quote(key));
                    visit(value, keys)?;
                }
            }
        }
        Ok(())
    }
    let mut keys = std::collections::BTreeSet::new();
    visit(&Item::parse(document)?, &mut keys)?;
    Ok(keys.into_iter().collect())
}
