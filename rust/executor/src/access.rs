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

use crate::plan::{PrimaryKeySelection, PrimaryKeyOperand};

/// Bounds resolved for one parameter set on a statement snapshot.
#[derive(Clone, Copy)]
pub enum ScanBounds<'key> {
    /// A secondary lookup has already encoded the complete base key.
    Encoded(&'key [u8]),
    /// Complete primary key, in declaration order, before storage encoding.
    Point(&'key [scalar::ScalarValue]),
    Full,
    PrimaryKey(i64),
    PrimaryRange { first: i64, last: i64 },
}

fn resolve_key(
    key: PrimaryKeyOperand,
    parameters: &[scalar::ScalarValue],
) -> Result<Option<i128>, scalar::Error> {
    use scalar::Error;
    match key {
        PrimaryKeyOperand::Signed(value) => Ok(Some(i128::from(value))),
        PrimaryKeyOperand::Parameter(slot) => Ok(parameters
            .get(slot)
            .ok_or(Error::MissingInput)?
            .as_i64()?
            .map(i128::from)),
    }
}

pub(super) fn resolve(
    access: PrimaryKeySelection,
    parameters: &[scalar::ScalarValue],
) -> Result<Option<ScanBounds<'static>>, scalar::Error> {
    match access {
        PrimaryKeySelection::Full => Ok(Some(ScanBounds::Full)),
        PrimaryKeySelection::Point(key) => Ok(resolve_key(key, parameters)?
            .and_then(|key| i64::try_from(key).ok())
            .map(ScanBounds::PrimaryKey)),
        PrimaryKeySelection::Range { lower, upper } => {
            let (Some(lower), Some(upper)) = (
                resolve_key(lower, parameters)?,
                resolve_key(upper, parameters)?,
            ) else {
                return Ok(None);
            };
            let (Ok(first), Ok(last)) = (
                i64::try_from(lower.max(i128::from(i64::MIN))),
                i64::try_from(upper.min(i128::from(i64::MAX))),
            ) else {
                return Ok(None);
            };
            Ok((first <= last).then_some(ScanBounds::PrimaryRange { first, last }))
        }
    }
}

pub(super) fn point<'a>(
    arguments: &[crate::plan::KeyArgument],
    parameters: &[scalar::ScalarValue],
    values: &'a mut Vec<scalar::ScalarValue>,
) -> Result<Option<ScanBounds<'a>>, scalar::Error> {
    use crate::plan::KeyArgument;
    values.reserve(arguments.len());
    for arg in arguments {
        let value = match arg {
            KeyArgument::Value(v) => v,
            KeyArgument::Parameter(index) => parameters.get(*index).ok_or(scalar::Error::MissingInput)?,
        };
        if value.is_null() { return Ok(None); }
        values.push(value.clone());
    }
    Ok(Some(ScanBounds::Point(values)))
}
