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

//! Change a JSONB document without rounding numeric values through floating point.
use super::{normalize, BTreeMap, RawValue};

#[derive(Debug)]
pub enum MutationError {
    Scalar,
    NullPath(usize),
    InvalidIndex(usize, String),
    InvalidDocument,
}

impl From<serde_json::Error> for MutationError {
    fn from(_: serde_json::Error) -> Self {
        Self::InvalidDocument
    }
}

fn render(value: &str) -> Result<String, MutationError> {
    normalize(value).map_err(|_| MutationError::InvalidDocument)
}

/// Remove an object key or every matching string in a top-level array.
pub fn delete_key(document: &str, key: &str) -> Result<String, MutationError> {
    let encoded = if document.starts_with('{') {
        let mut object: BTreeMap<String, &RawValue> = serde_json::from_str(document)?;
        object.remove(key);
        serde_json::to_string(&object)?
    } else if document.starts_with('[') {
        let items: Vec<&RawValue> = serde_json::from_str(document)?;
        let mut kept = Vec::new();
        for item in items {
            if !item.get().starts_with('"') || serde_json::from_str::<String>(item.get())? != key {
                kept.push(item);
            }
        }
        serde_json::to_string(&kept)?
    } else {
        return Err(MutationError::Scalar);
    };
    render(&encoded)
}

pub fn set_path(
    document: &str,
    path: &[Option<String>],
    new_value: &str,
    create: bool,
) -> Result<String, MutationError> {
    if !document.starts_with(['{', '[']) {
        return Err(MutationError::Scalar);
    }
    if path.is_empty() || (!create && matches!(document, "{}" | "[]")) {
        return Ok(document.to_owned());
    }
    let value = serde_json::from_str::<&RawValue>(new_value)?;
    render(change(document, path, 0, value, create)?.get())
}

// Only the final step can create an item. A missing intermediate key or
// out-of-bounds intermediate subscript leaves the original document intact.
fn change(
    raw: &str,
    path: &[Option<String>],
    depth: usize,
    value: &RawValue,
    create: bool,
) -> Result<Box<RawValue>, MutationError> {
    if depth > crate::DEFAULT_MAX_DEPTH as usize {
        return Err(MutationError::InvalidDocument);
    }
    let Some(step) = path.get(depth) else {
        return Ok(value.to_owned());
    };
    let key = step.as_deref().ok_or(MutationError::NullPath(depth + 1))?;
    let insert = create && depth + 1 == path.len();
    let encoded = if raw.starts_with('{') {
        let mut object: BTreeMap<String, Box<RawValue>> = serde_json::from_str(raw)?;
        if let Some(child) = object.get_mut(key) {
            *child = change(child.get(), path, depth + 1, value, create)?;
        } else if insert {
            object.insert(key.to_owned(), value.to_owned());
        }
        serde_json::to_string(&object)?
    } else if raw.starts_with('[') {
        let mut items: Vec<Box<RawValue>> = serde_json::from_str(raw)?;
        let index = key
            .trim_start()
            .parse::<i32>()
            .map_err(|_| MutationError::InvalidIndex(depth + 1, key.to_owned()))?;
        let offset = if index < 0 {
            items.len().checked_sub(index.unsigned_abs() as usize)
        } else {
            Some(index as usize)
        };
        if let Some(child) = offset.and_then(|i| items.get_mut(i)) {
            *child = change(child.get(), path, depth + 1, value, create)?;
        } else if insert {
            if index < 0 {
                items.insert(0, value.to_owned());
            } else {
                items.push(value.to_owned());
            }
        }
        serde_json::to_string(&items)?
    } else {
        raw.to_owned()
    };
    Ok(RawValue::from_string(encoded)?)
}
