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

use crate::{TextCollation, Error, OverflowPolicy, ScalarView, TypedValue};
use sql_types::{LogicalTypeId, LogicalType};
use std::cmp::Ordering;
use std::sync::Arc;

pub(crate) fn cast(
    declaration: &LogicalType,
    value: ScalarView<'_>,
    policy: OverflowPolicy,
) -> Result<TypedValue, Error> {
    declaration.labels().ok_or(Error::TypeMismatch)?;
    match value {
        ScalarView::Null(_) => Ok(TypedValue::null(declaration.clone())),
        ScalarView::Signed { value, .. } => cast_integer(declaration, value as u64, policy),
        ScalarView::Unsigned { value, .. } => cast_integer(declaration, value, policy),
        ScalarView::Enum {
            index,
            declaration: source,
            ..
        } if source.id() == LogicalTypeId::Enum && declaration.id() == LogicalTypeId::Enum => {
            if index == 0 {
                return Ok(TypedValue::enumeration(declaration, 0)?);
            }
            let label = source
                .labels()
                .and_then(|labels| labels.get(usize::from(index - 1)))
                .ok_or(Error::DataTruncated)?;
            parse_enum(declaration, label, policy)
        }
        ScalarView::Text { bytes, .. } => match declaration.id() {
            LogicalTypeId::Enum => parse_enum(declaration, bytes, policy),
            LogicalTypeId::Set => parse_set(declaration, bytes, policy),
            _ => Err(Error::TypeMismatch),
        },
        _ => Err(Error::TypeMismatch),
    }
}

pub(crate) fn to_text(
    declaration: &LogicalType,
    value: ScalarView<'_>,
    text_type: TextCollation,
) -> Result<TypedValue, Error> {
    let bytes = match (declaration.id(), value) {
        (_, ScalarView::Null(_)) => return Ok(TypedValue::NULL),
        (
            LogicalTypeId::Enum,
            ScalarView::Enum {
                index,
                declaration: t,
                ..
            },
        ) if t == declaration => enum_label(declaration, index)?,
        (
            LogicalTypeId::Set,
            ScalarView::Set {
                mask,
                declaration: t,
                ..
            },
        ) if t == declaration => set_labels(declaration, mask)?,
        _ => return Err(Error::TypeMismatch),
    };
    Ok(TypedValue::text(bytes, text_type))
}

fn enum_label(declaration: &LogicalType, index: u16) -> Result<Arc<[u8]>, Error> {
    match index.checked_sub(1) {
        None => Ok(Arc::from([])),
        Some(index) => declaration
            .labels()
            .ok_or(Error::TypeMismatch)?
            .get(usize::from(index))
            .cloned()
            .ok_or(Error::DataTruncated),
    }
}

fn set_labels(declaration: &LogicalType, mask: u64) -> Result<Arc<[u8]>, Error> {
    if mask > mask_limit(declaration) {
        return Err(Error::DataTruncated);
    }
    let mut bytes = Vec::new();
    let count = declaration.labels().expect("label domain").len();
    for (index, label) in declaration
        .labels()
        .expect("label domain")
        .iter()
        .enumerate()
    {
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
    value: u64,
    policy: OverflowPolicy,
) -> Result<TypedValue, Error> {
    match declaration.id() {
        LogicalTypeId::Enum
            if value != 0 && value <= declaration.labels().expect("label domain").len() as u64 =>
        {
            Ok(TypedValue::enumeration(declaration, value as u16)?)
        }
        LogicalTypeId::Enum => truncated(TypedValue::enumeration(declaration, 0)?, policy),
        LogicalTypeId::Set if value <= mask_limit(declaration) => {
            Ok(TypedValue::set(declaration, value)?)
        }
        LogicalTypeId::Set => truncated(
            TypedValue::set(declaration, value & mask_limit(declaration))?,
            policy,
        ),
        _ => Err(Error::TypeMismatch),
    }
}

fn parse_enum(
    declaration: &LogicalType,
    bytes: &[u8],
    policy: OverflowPolicy,
) -> Result<TypedValue, Error> {
    if let Some(index) = find_label(declaration, trim_spaces(bytes)) {
        Ok(TypedValue::enumeration(declaration, (index + 1) as u16)?)
    } else if let Some(value) = parse_unsigned(bytes)
        .filter(|&n| n <= declaration.labels().expect("label domain").len() as u64)
    {
        Ok(TypedValue::enumeration(declaration, value as u16)?)
    } else {
        truncated(TypedValue::enumeration(declaration, 0)?, policy)
    }
}

fn parse_set(
    declaration: &LogicalType,
    bytes: &[u8],
    policy: OverflowPolicy,
) -> Result<TypedValue, Error> {
    if bytes.is_empty() {
        return Ok(TypedValue::set(declaration, 0)?);
    }
    let mut mask = 0;
    let mut unmatched = false;
    for label in trim_spaces(bytes).split(|&byte| byte == b',') {
        if let Some(index) = find_label(declaration, label) {
            mask |= 1_u64 << index;
        } else {
            unmatched = true;
        }
    }
    if !unmatched {
        Ok(TypedValue::set(declaration, mask)?)
    } else if let Some(value) = parse_unsigned(bytes) {
        if value <= mask_limit(declaration) {
            Ok(TypedValue::set(declaration, value)?)
        } else {
            truncated(TypedValue::set(declaration, 0)?, policy)
        }
    } else {
        truncated(TypedValue::set(declaration, mask)?, policy)
    }
}

fn mask_limit(declaration: &LogicalType) -> u64 {
    1_u64
        .checked_shl(declaration.labels().expect("label domain").len() as u32)
        .map_or(u64::MAX, |limit| limit - 1)
}

fn find_label(declaration: &LogicalType, bytes: &[u8]) -> Option<usize> {
    let collation = declaration.collation()?;
    declaration
        .labels()?
        .iter()
        .position(|label| collation.compare_no_pad(bytes, label) == Ordering::Equal)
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
