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
use super::{escape, normalize, raw, Error};

#[derive(Debug)]
pub enum MutationError {
    Scalar,
    ExistingKey,
    ObjectIndex,
    NullPath(usize),
    InvalidIndex(usize, String),
    InvalidDocument,
}

impl From<Error> for MutationError {
    fn from(_: Error) -> Self {
        Self::InvalidDocument
    }
}

fn render(value: &str) -> Result<String, MutationError> {
    normalize(value).map_err(|_| MutationError::InvalidDocument)
}

/// Remove an object key or every matching string in a top-level array.
pub fn delete_key(document: &str, key: &str) -> Result<String, MutationError> {
    delete_keys(document, &[key])
}

pub fn delete_keys(document: &str, keys: &[&str]) -> Result<String, MutationError> {
    let keys = keys
        .iter()
        .copied()
        .collect::<std::collections::HashSet<_>>();
    let encoded = if document.starts_with('{') {
        let mut object = raw::editable_object(document)?;
        object.retain(|name, _| !keys.contains(name.as_str()));
        raw::write_object(&object)?
    } else if document.starts_with('[') {
        let items = raw::editable_array(document)?;
        let mut kept = Vec::new();
        for item in items {
            if !item.starts_with('"')
                || !keys.contains(escape::unquote(&item)?.as_ref())
            {
                kept.push(item);
            }
        }
        raw::write_array(&kept)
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
    let value = raw::document(new_value)?;
    edit(document, path, Edit::Set { value, create })
}

pub fn insert_path(
    document: &str,
    path: &[Option<String>],
    new_value: &str,
    after: bool,
) -> Result<String, MutationError> {
    let value = raw::document(new_value)?;
    edit(document, path, Edit::Insert { value, after })
}

pub fn delete_path(document: &str, path: &[Option<String>]) -> Result<String, MutationError> {
    edit(document, path, Edit::Delete)
}

pub fn delete_index(document: &str, index: i32) -> Result<String, MutationError> {
    if document.starts_with('{') {
        return Err(MutationError::ObjectIndex);
    }
    delete_path(document, &[Some(index.to_string())])
}

#[derive(Clone, Copy)]
enum Edit<'a> {
    Set { value: &'a str, create: bool },
    Insert { value: &'a str, after: bool },
    Delete,
}

impl<'a> Edit<'a> {
    fn addition(self) -> Option<&'a str> {
        match self {
            Self::Insert { value, .. }
            | Self::Set {
                value,
                create: true,
            } => Some(value),
            _ => None,
        }
    }
}

fn edit(document: &str, path: &[Option<String>], op: Edit<'_>) -> Result<String, MutationError> {
    if !document.starts_with(['{', '[']) {
        return Err(MutationError::Scalar);
    }
    if path.is_empty() || (op.addition().is_none() && matches!(document, "{}" | "[]")) {
        return Ok(document.to_owned());
    }
    render(&change(document, path, 0, op)?)
}

// Only the final step can create an item. A missing intermediate key or
// out-of-bounds intermediate subscript leaves the original document intact.
fn change(
    raw: &str,
    path: &[Option<String>],
    depth: usize,
    op: Edit<'_>,
) -> Result<String, MutationError> {
    if depth > crate::DEFAULT_MAX_DEPTH as usize {
        return Err(MutationError::InvalidDocument);
    }
    let key = path[depth]
        .as_deref()
        .ok_or(MutationError::NullPath(depth + 1))?;
    let last = depth + 1 == path.len();
    let encoded = if raw.starts_with('{') {
        let mut object = raw::editable_object(raw)?;
        if let Some(child) = object.get_mut(key) {
            if !last {
                *child = change(child, path, depth + 1, op)?.into();
            } else {
                match op {
                    Edit::Set { value, .. } => *child = value.into(),
                    Edit::Delete => {
                        object.remove(key);
                    }
                    Edit::Insert { .. } => return Err(MutationError::ExistingKey),
                }
            }
        } else if let Some(value) = op.addition().filter(|_| last) {
            object.insert(key.to_owned(), value.into());
        }
        raw::write_object(&object)?
    } else if raw.starts_with('[') {
        let mut items = raw::editable_array(raw)?;
        let index = key
            .trim_start()
            .parse::<i32>()
            .map_err(|_| MutationError::InvalidIndex(depth + 1, key.to_owned()))?;
        let offset = if index < 0 {
            items.len().checked_sub(index.unsigned_abs() as usize)
        } else {
            Some(index as usize)
        };
        if let Some(i) = offset.filter(|&i| i < items.len()) {
            if !last {
                items[i] = change(&items[i], path, depth + 1, op)?.into();
            } else {
                match op {
                    Edit::Set { value, .. } => items[i] = value.into(),
                    Edit::Insert { value, after } => {
                        items.insert(i + usize::from(after), value.into())
                    }
                    Edit::Delete => {
                        items.remove(i);
                    }
                }
            }
        } else if let Some(value) = op.addition().filter(|_| last) {
            if index < 0 {
                items.insert(0, value.into());
            } else {
                items.push(value.into());
            }
        }
        raw::write_array(&items)
    } else {
        raw.to_owned()
    };
    Ok(encoded)
}
