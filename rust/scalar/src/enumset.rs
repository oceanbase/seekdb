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

use crate::{Error, OverflowPolicy, ScalarValue, ScalarValueView, TextCollation};
use std::cmp::Ordering;
use std::sync::Arc;
use types::{LogicalType, LogicalTypeId};

pub(crate) fn cast(
    declaration: &LogicalType,
    value: ScalarValueView<'_>,
    policy: OverflowPolicy,
) -> Result<ScalarValue, Error> {
    declaration.labels().ok_or(Error::TypeMismatch)?;
    match value {
        ScalarValueView::Null(_) => Ok(ScalarValue::null(declaration.clone())),
        ScalarValueView::Signed { value, .. } => cast_integer(declaration, value as u64, policy),
        ScalarValueView::Unsigned { value, .. } => cast_integer(declaration, value, policy),
        ScalarValueView::Enum {
            index,
            declaration: source,
            ..
        } if source.id() == LogicalTypeId::Enum && declaration.id() == LogicalTypeId::Enum => {
            if index == 0 {
                return Ok(ScalarValue::enumeration(declaration, 0)?);
            }
            let label = source
                .labels()
                .and_then(|labels| labels.get(usize::from(index - 1)))
                .ok_or(Error::DataTruncated)?;
            parse_enum(declaration, label, policy)
        }
        ScalarValueView::Text { bytes, collation, .. }
            if declaration.collation().is_some_and(|rule| rule.charset() == collation.charset()) =>
        match declaration.id() {
            LogicalTypeId::Enum => parse_enum(declaration, bytes, policy),
            LogicalTypeId::Set => parse_set(declaration, bytes, policy),
            _ => Err(Error::TypeMismatch),
        },
        _ => Err(Error::TypeMismatch),
    }
}

pub(crate) fn to_text(
    declaration: &LogicalType,
    value: ScalarValueView<'_>,
    text_type: TextCollation,
) -> Result<ScalarValue, Error> {
    let bytes = match (declaration.id(), value) {
        (_, ScalarValueView::Null(_)) => return Ok(ScalarValue::NULL),
        (
            LogicalTypeId::Enum,
            ScalarValueView::Enum {
                index,
                declaration: t,
                ..
            },
        ) if t == declaration => enum_label(declaration, index)?,
        (
            LogicalTypeId::Set,
            ScalarValueView::Set {
                mask,
                declaration: t,
                ..
            },
        ) if t == declaration => set_labels(declaration, mask)?,
        _ => return Err(Error::TypeMismatch),
    };
    let source = declaration.collation().ok_or(Error::TypeMismatch)?.charset();
    if source != text_type.charset() {
        return Err(Error::TypeMismatch);
    }
    ScalarValue::text(bytes, text_type).map_err(|_| Error::TypeMismatch)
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
) -> Result<ScalarValue, Error> {
    match declaration.id() {
        LogicalTypeId::Enum
            if value != 0 && value <= declaration.labels().expect("label domain").len() as u64 =>
        {
            Ok(ScalarValue::enumeration(declaration, value as u16)?)
        }
        LogicalTypeId::Enum => truncated(ScalarValue::enumeration(declaration, 0)?, policy),
        LogicalTypeId::Set if value <= mask_limit(declaration) => {
            Ok(ScalarValue::set(declaration, value)?)
        }
        LogicalTypeId::Set => truncated(
            ScalarValue::set(declaration, value & mask_limit(declaration))?,
            policy,
        ),
        _ => Err(Error::TypeMismatch),
    }
}

fn parse_enum(
    declaration: &LogicalType,
    bytes: &[u8],
    policy: OverflowPolicy,
) -> Result<ScalarValue, Error> {
    if let Some(index) = find_label(declaration, bytes) {
        Ok(ScalarValue::enumeration(declaration, (index + 1) as u16)?)
    } else if let Some(value) = parse_unsigned(bytes)
        .filter(|&n| n <= declaration.labels().expect("label domain").len() as u64)
    {
        Ok(ScalarValue::enumeration(declaration, value as u16)?)
    } else {
        truncated(ScalarValue::enumeration(declaration, 0)?, policy)
    }
}

fn parse_set(
    declaration: &LogicalType,
    bytes: &[u8],
    policy: OverflowPolicy,
) -> Result<ScalarValue, Error> {
    if bytes.is_empty() {
        return Ok(ScalarValue::set(declaration, 0)?);
    }
    let mut mask = 0;
    let mut unmatched = false;
    for label in bytes.split(|&byte| byte == b',') {
        if let Some(index) = find_label(declaration, label) {
            mask |= 1_u64 << index;
        } else {
            unmatched = true;
        }
    }
    if !unmatched {
        Ok(ScalarValue::set(declaration, mask)?)
    } else if let Some(value) = parse_unsigned(bytes) {
        if value <= mask_limit(declaration) {
            Ok(ScalarValue::set(declaration, value)?)
        } else {
            truncated(ScalarValue::set(declaration, 0)?, policy)
        }
    } else {
        truncated(ScalarValue::set(declaration, mask)?, policy)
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
        .position(|label| collation.compare(bytes, label) == Ordering::Equal)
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

fn truncated(value: ScalarValue, policy: OverflowPolicy) -> Result<ScalarValue, Error> {
    match policy {
        OverflowPolicy::Clamp => Ok(value),
        OverflowPolicy::Error => Err(Error::DataTruncated),
    }
}
