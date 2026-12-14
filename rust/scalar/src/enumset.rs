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

use crate::{Error, OverflowPolicy, ScalarView, TextType, TypedValue};
use sql_types::{EnumSetKind, EnumSetType, LogicalType};
use std::cmp::Ordering;
use std::sync::Arc;

pub(crate) fn cast(
    declaration: &LogicalType,
    value: ScalarView<'_>,
    policy: OverflowPolicy,
) -> Result<TypedValue, Error> {
    let definition = declaration.as_enum_set().ok_or(Error::TypeMismatch)?;
    match value {
        ScalarView::Null(_) => Ok(TypedValue::null(declaration.clone())),
        ScalarView::Signed(value, _) => cast_integer(declaration, definition, value as u64, policy),
        ScalarView::Unsigned(value, _) => cast_integer(declaration, definition, value, policy),
        ScalarView::Text(bytes, _, _) => match definition.kind() {
            EnumSetKind::Enum => parse_enum(declaration, definition, bytes, policy),
            EnumSetKind::Set => parse_set(declaration, definition, bytes, policy),
        },
        _ => Err(Error::TypeMismatch),
    }
}

pub(crate) fn to_text(
    definition: &EnumSetType,
    value: ScalarView<'_>,
    text_type: TextType,
) -> Result<TypedValue, Error> {
    let bytes = match (definition.kind(), value) {
        (_, ScalarView::Null(_)) => return Ok(TypedValue::NULL),
        (EnumSetKind::Enum, ScalarView::Enum(index, t)) if t.as_enum_set() == Some(definition) => {
            enum_label(definition, index)?
        }
        (EnumSetKind::Set, ScalarView::Set(mask, t)) if t.as_enum_set() == Some(definition) => {
            set_labels(definition, mask)?
        }
        _ => return Err(Error::TypeMismatch),
    };
    Ok(TypedValue::text(bytes, text_type))
}

fn enum_label(definition: &EnumSetType, index: u16) -> Result<Arc<[u8]>, Error> {
    match index.checked_sub(1) {
        None => Ok(Arc::from([])),
        Some(index) => definition
            .labels()
            .get(usize::from(index))
            .cloned()
            .ok_or(Error::DataTruncated),
    }
}

fn set_labels(definition: &EnumSetType, mask: u64) -> Result<Arc<[u8]>, Error> {
    if mask > mask_limit(definition) {
        return Err(Error::DataTruncated);
    }
    let mut bytes = Vec::new();
    let count = definition.labels().len().min(u64::BITS as usize);
    for (index, label) in definition.labels().iter().take(count).enumerate() {
        let bit = 1_u64 << index;
        if mask & bit != 0 && !label.is_empty() {
            bytes.extend_from_slice(label);
            if index + 1 < count && mask >= bit << 1 {
                bytes.push(b',');
            }
        }
    }
    Ok(Arc::from(bytes))
}

fn cast_integer(
    declaration: &LogicalType,
    definition: &EnumSetType,
    value: u64,
    policy: OverflowPolicy,
) -> Result<TypedValue, Error> {
    match definition.kind() {
        EnumSetKind::Enum if value != 0 && value <= definition.labels().len() as u64 => {
            Ok(TypedValue::enumeration(declaration, value as u16)?)
        }
        EnumSetKind::Enum => truncated(TypedValue::enumeration(declaration, 0)?, policy),
        EnumSetKind::Set if value <= mask_limit(definition) => {
            Ok(TypedValue::set(declaration, value)?)
        }
        EnumSetKind::Set => truncated(
            TypedValue::set(declaration, value & mask_limit(definition))?,
            policy,
        ),
    }
}

fn parse_enum(
    declaration: &LogicalType,
    definition: &EnumSetType,
    bytes: &[u8],
    policy: OverflowPolicy,
) -> Result<TypedValue, Error> {
    if let Some(index) = find_label(definition, trim_spaces(bytes)) {
        Ok(TypedValue::enumeration(declaration, (index + 1) as u16)?)
    } else if let Some(value) =
        parse_unsigned(bytes).filter(|&n| n <= definition.labels().len() as u64)
    {
        Ok(TypedValue::enumeration(declaration, value as u16)?)
    } else {
        truncated(TypedValue::enumeration(declaration, 0)?, policy)
    }
}

fn parse_set(
    declaration: &LogicalType,
    definition: &EnumSetType,
    bytes: &[u8],
    policy: OverflowPolicy,
) -> Result<TypedValue, Error> {
    if bytes.is_empty() {
        return Ok(TypedValue::set(declaration, 0)?);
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
        Ok(TypedValue::set(declaration, mask)?)
    } else if let Some(value) = parse_unsigned(bytes) {
        if value <= mask_limit(definition) {
            Ok(TypedValue::set(declaration, value)?)
        } else {
            truncated(TypedValue::set(declaration, 0)?, policy)
        }
    } else {
        truncated(TypedValue::set(declaration, mask)?, policy)
    }
}

fn mask_limit(definition: &EnumSetType) -> u64 {
    1_u64
        .checked_shl(definition.labels().len() as u32)
        .map_or(u64::MAX, |limit| limit - 1)
}

fn find_label(definition: &EnumSetType, bytes: &[u8]) -> Option<usize> {
    definition
        .labels()
        .iter()
        .position(|label| definition.collation().compare_no_pad(bytes, label) == Ordering::Equal)
}

fn trim_spaces(bytes: &[u8]) -> &[u8] {
    let end = bytes
        .iter()
        .rposition(|&byte| byte != b' ')
        .map_or(0, |index| index + 1);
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

fn truncated(value: TypedValue, policy: OverflowPolicy) -> Result<TypedValue, Error> {
    match policy {
        OverflowPolicy::Clamp => Ok(value),
        OverflowPolicy::Error => Err(Error::DataTruncated),
    }
}
