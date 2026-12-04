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

use crate::{Error, OverflowPolicy, SqlCollation, TextType, Value, ValueRef};
use sql_types::{EnumSetKind, EnumSetType};
use std::cmp::Ordering;
use std::sync::Arc;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EnumSetInner {
    pub kind: EnumSetKind,
    pub numeric: u64,
    pub label: Arc<[u8]>,
}

pub(crate) fn cast(definition: &EnumSetType, value: ValueRef<'_>, policy: OverflowPolicy) -> Result<Value, Error> {
    match value {
        ValueRef::Null => Ok(Value::Null),
        ValueRef::Signed(value) => cast_integer(definition, value as u64, policy),
        ValueRef::Unsigned(value) => cast_integer(definition, value, policy),
        ValueRef::Text(bytes, text_type)
            if matches!(text_type.collation, SqlCollation::Native(_)) =>
        {
            match definition.kind() {
                EnumSetKind::Enum => parse_enum(definition, bytes, policy),
                EnumSetKind::Set => parse_set(definition, bytes, policy),
            }
        }
        _ => Err(Error::TypeMismatch),
    }
}

pub(crate) fn to_text(definition: &EnumSetType, value: ValueRef<'_>, text_type: TextType) -> Result<Value, Error> {
    let bytes = match (definition.kind(), value) {
        (_, ValueRef::Null) => return Ok(Value::Null),
        (EnumSetKind::Enum, ValueRef::Enum(index)) => enum_label(definition, index)?,
        (EnumSetKind::Set, ValueRef::Set(mask)) => set_labels(definition, mask, false)?,
        _ => return Err(Error::TypeMismatch),
    };
    Ok(Value::Text(bytes, text_type))
}

/// Preserve both representations so the consuming SQL target can select its coercion.
pub(crate) fn to_inner(definition: &EnumSetType, value: ValueRef<'_>) -> Result<Value, Error> {
    let (numeric, label) = match (definition.kind(), value) {
        (_, ValueRef::Null) => return Ok(Value::Null),
        (EnumSetKind::Enum, ValueRef::Enum(index)) => (u64::from(index), enum_label(definition, index)?),
        (EnumSetKind::Set, ValueRef::Set(mask)) => (mask, set_labels(definition, mask, true)?),
        _ => return Err(Error::TypeMismatch),
    };
    Ok(Value::EnumSetInner(Arc::new(EnumSetInner { kind: definition.kind(), numeric, label })))
}

fn enum_label(definition: &EnumSetType, index: u16) -> Result<Arc<[u8]>, Error> {
    match index.checked_sub(1) {
        None => Ok(Arc::from([])),
        Some(index) => definition.labels().get(usize::from(index)).cloned().ok_or(Error::DataTruncated),
    }
}

fn set_labels(definition: &EnumSetType, mask: u64, for_inner_value: bool) -> Result<Arc<[u8]>, Error> {
    if mask > mask_limit(definition) {
        return Err(Error::DataTruncated);
    }
    let mut bytes = Vec::new();
    let count = definition.labels().len().min(u64::BITS as usize);
    for (index, label) in definition.labels().iter().take(count).enumerate() {
        let bit = 1_u64 << index;
        if mask & bit != 0 && (for_inner_value || !label.is_empty()) {
            bytes.extend_from_slice(label);
            let separator = if for_inner_value {
                mask >= bit << 1
            } else {
                index + 1 < count && mask >= bit << 1
            };
            if separator {
                bytes.push(b',');
            }
        }
    }
    Ok(Arc::from(bytes))
}

fn cast_integer(definition: &EnumSetType, value: u64, policy: OverflowPolicy) -> Result<Value, Error> {
    match definition.kind() {
        EnumSetKind::Enum if value != 0 && value <= definition.labels().len() as u64 => {
            Ok(Value::Enum(value as u16))
        }
        EnumSetKind::Enum => truncated(Value::Enum(0), policy),
        EnumSetKind::Set if value <= mask_limit(definition) => Ok(Value::Set(value)),
        EnumSetKind::Set => truncated(Value::Set(value & mask_limit(definition)), policy),
    }
}

fn parse_enum(definition: &EnumSetType, bytes: &[u8], policy: OverflowPolicy) -> Result<Value, Error> {
    if let Some(index) = find_label(definition, trim_spaces(bytes)) {
        Ok(Value::Enum((index + 1) as u16))
    } else if let Some(value) = parse_unsigned(bytes).filter(|&n| n <= definition.labels().len() as u64) {
        Ok(Value::Enum(value as u16))
    } else {
        truncated(Value::Enum(0), policy)
    }
}

fn parse_set(definition: &EnumSetType, bytes: &[u8], policy: OverflowPolicy) -> Result<Value, Error> {
    if bytes.is_empty() {
        return Ok(Value::Set(0));
    }
    let mut mask = 0;
    let mut unmatched = false;
    for label in trim_spaces(bytes).split(|&byte| byte == b',') {
        if let Some(index) = find_label(definition, label) {
            mask |= 1_u64 << (index % u64::BITS as usize);
        } else {
            unmatched = true;
        }
    }
    if !unmatched {
        Ok(Value::Set(mask))
    } else if let Some(value) = parse_unsigned(bytes) {
        if value <= mask_limit(definition) {
            Ok(Value::Set(value))
        } else {
            truncated(Value::Set(0), policy)
        }
    } else {
        truncated(Value::Set(mask), policy)
    }
}

fn mask_limit(definition: &EnumSetType) -> u64 {
    1_u64.checked_shl(definition.labels().len() as u32).map_or(u64::MAX, |limit| limit - 1)
}

fn find_label(definition: &EnumSetType, bytes: &[u8]) -> Option<usize> {
    definition.labels().iter().position(|label| crate::collation::compare_no_pad(definition.collation(), bytes, label) == Ordering::Equal)
}

fn trim_spaces(bytes: &[u8]) -> &[u8] {
    let end = bytes.iter().rposition(|&byte| byte != b' ').map_or(0, |index| index + 1);
    &bytes[..end]
}

fn parse_unsigned(bytes: &[u8]) -> Option<u64> {
    if bytes.is_empty() {
        return None;
    }
    bytes.iter().try_fold(0_u64, |value, &byte| {
        let digit = byte.checked_sub(b'0').filter(|&digit| digit <= 9)?;
        value.checked_mul(10)?.checked_add(u64::from(digit))
    })
}

fn truncated(value: Value, policy: OverflowPolicy) -> Result<Value, Error> {
    match policy {
        OverflowPolicy::Clamp => Ok(value),
        OverflowPolicy::Error => Err(Error::DataTruncated),
    }
}
