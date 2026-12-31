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
use super::{normalize, raw, Error};

#[derive(Debug)]
pub enum AssignmentError {
    InvalidIndex(usize, String),
    OutOfRange(usize, i32),
    Scalar,
    Limit,
    InvalidDocument,
}

impl From<Error> for AssignmentError {
    fn from(_: Error) -> Self {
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
    normalize(&json).map_err(|_| AssignmentError::InvalidDocument)
}

fn descend(
    raw: Option<&str>,
    keys: &[String],
    depth: usize,
    replacement: &str,
    budget: &mut usize,
) -> Result<String, AssignmentError> {
    if depth > crate::DEFAULT_MAX_DEPTH as usize {
        return Err(AssignmentError::Limit);
    }
    let Some(key) = keys.get(depth) else {
        return Ok(raw::document(replacement)?.to_owned());
    };
    let index = key.trim_start().parse::<i32>();
    let encoded = match raw.map(|s| s.as_bytes().first().copied()) {
        Some(Some(b'[')) | None if raw.is_some() || index.is_ok() => {
            let mut items = raw::editable_array(raw.unwrap_or("[]"))?;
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
            let child = items.get(slot).map(|item| item.as_ref());
            let value = descend(child, keys, depth + 1, replacement, budget)?;
            if slot < items.len() {
                items[slot] = value.into();
                raw::write_array(&items)
            } else {
                // Stream padding directly instead of allocating a node for
                // every missing element. Check the budget before growing it.
                let gap = slot - items.len();
                let bytes = gap.checked_mul(5).ok_or(AssignmentError::Limit)?;
                *budget = budget.checked_sub(bytes).ok_or(AssignmentError::Limit)?;
                if bytes > 0x0fff_ffff {
                    return Err(AssignmentError::Limit);
                }
                let mut array = raw::write_array(&items);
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
                array.push_str(&value);
                array.push(']');
                array
            }
        }
        Some(Some(b'{')) | None => {
            let mut object = raw::editable_object(raw.unwrap_or("{}"))?;
            let value = descend(
                object.get(key).map(|item| item.as_ref()),
                keys,
                depth + 1,
                replacement,
                budget,
            )?;
            object.insert(key.to_owned(), value.into());
            raw::write_object(&object)?
        }
        _ => return Err(AssignmentError::Scalar),
    };
    Ok(encoded)
}
