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

//! JSONB subscript assignments create absent intermediate containers and
//! pad array gaps, unlike jsonb_set. Never reinterpret an existing scalar.
use super::{normalize, RawValue};
use std::collections::BTreeMap;

#[derive(Debug)]
pub enum AssignmentError {
    InvalidIndex(usize, String),
    OutOfRange(usize, i32),
    Scalar,
    Limit,
    InvalidDocument,
}

impl From<serde_json::Error> for AssignmentError {
    fn from(_: serde_json::Error) -> Self {
        Self::InvalidDocument
    }
}

pub fn assign(
    document: Option<&str>,
    array_root: bool,
    keys: &[String],
    replacement: Option<&str>,
    max_bytes: usize,
) -> Result<String, AssignmentError> {
    let root = document.unwrap_or(if array_root { "[]" } else { "{}" });
    let value = replacement.unwrap_or("null");
    let mut budget = max_bytes;
    let json = descend(Some(root), keys, 0, value, &mut budget)?;
    normalize(json.get()).map_err(|_| AssignmentError::InvalidDocument)
}

fn descend(
    raw: Option<&str>,
    keys: &[String],
    depth: usize,
    replacement: &str,
    budget: &mut usize,
) -> Result<Box<RawValue>, AssignmentError> {
    if depth > crate::DEFAULT_MAX_DEPTH as usize {
        return Err(AssignmentError::Limit);
    }
    let Some(key) = keys.get(depth) else {
        return Ok(serde_json::from_str(replacement)?);
    };
    let index = key.trim_start().parse::<i32>();
    let encoded = match raw.map(|s| s.as_bytes().first().copied()) {
        Some(Some(b'[')) | None if raw.is_some() || index.is_ok() => {
            let mut items: Vec<Box<RawValue>> = serde_json::from_str(raw.unwrap_or("[]"))?;
            let index = index.map_err(|_| AssignmentError::InvalidIndex(depth + 1, key.clone()))?;
            let slot = if index < 0 {
                if raw.is_none() {
                    0
                } else {
                    items
                        .len()
                        .checked_sub(index.unsigned_abs() as usize)
                        .ok_or(AssignmentError::OutOfRange(depth + 1, index))?
                }
            } else {
                index as usize
            };
            let child = items.get(slot).map(|item| item.get());
            let value = descend(child, keys, depth + 1, replacement, budget)?;
            if slot < items.len() {
                items[slot] = value;
                serde_json::to_string(&items)?
            } else {
                // Stream padding directly instead of allocating a node for
                // every missing element. Check the budget before growing it.
                let gap = slot - items.len();
                let bytes = gap.checked_mul(5).ok_or(AssignmentError::Limit)?;
                *budget = budget.checked_sub(bytes).ok_or(AssignmentError::Limit)?;
                if bytes > 0x0fff_ffff {
                    return Err(AssignmentError::Limit);
                }
                let mut array = serde_json::to_string(&items)?;
                array.pop();
                if !items.is_empty() {
                    array.push(',');
                }
                array
                    .try_reserve(bytes)
                    .map_err(|_| AssignmentError::Limit)?;
                for _ in 0..gap {
                    array.push_str("null,");
                }
                array.push_str(value.get());
                array.push(']');
                array
            }
        }
        Some(Some(b'{')) | None => {
            let mut object: BTreeMap<String, Box<RawValue>> =
                serde_json::from_str(raw.unwrap_or("{}"))?;
            let value = descend(
                object.get(key).map(|item| item.get()),
                keys,
                depth + 1,
                replacement,
                budget,
            )?;
            object.insert(key.to_owned(), value);
            serde_json::to_string(&object)?
        }
        _ => return Err(AssignmentError::Scalar),
    };
    Ok(RawValue::from_string(encoded)?)
}
