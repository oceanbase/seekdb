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

use crate::{
    CharacterAssignment, Error, EvalContext, TypedValue, ScalarView, Warning, assign_character,
    canonical_datetime, cast_integer,
};
use row_data::{DateRepresentation, FractionalSecondsMode, OverflowPolicy, Temporal};
use sql_types::{LogicalType, LogicalTypeId, };

#[derive(Clone, Copy)]
pub struct AssignmentMode {
    pub strict: bool,
    pub reject_zero_dates: bool,
    pub truncate_fraction: bool,
}

impl Default for AssignmentMode {
    fn default() -> Self {
        Self {
            strict: true,
            reject_zero_dates: false,
            truncate_fraction: false,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AssignmentSite {
    pub column: u64,
    pub row: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AssignmentIssue {
    OutOfRange,
    TooLong,
    InvalidDateTime,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AssignmentDiagnostic {
    pub site: AssignmentSite,
    pub issue: AssignmentIssue,
}

pub(super) fn apply(
    value: TypedValue,
    target_type: &LogicalType,
    context: EvalContext<'_>,
) -> Result<TypedValue, Error> {
    match value.view() {
        ScalarView::Null(_) => Ok(TypedValue::NULL),
        _ if let Some(target) = target_type.integer_id() => apply_policy(
            context,
            AssignmentIssue::OutOfRange,
            |error| {
                matches!(
                    error,
                    Error::SignedOutOfRange { .. }
                        | Error::UnsignedOutOfRange { .. }
                        | Error::IntegerDomainOutOfRange
                        | Error::FloatOutOfRange
                )
            },
            |overflow| cast_integer(target, &value, overflow),
        ),
        ScalarView::Text(..) if let Some(target) = target_type.as_character() => {
            let bytes = value.into_bytes()?;
            let assignment = if target_type.id() == LogicalTypeId::Char {
                CharacterAssignment::Fixed { pad: false }
            } else {
                CharacterAssignment::Varying
            };
            apply_policy(
                context,
                AssignmentIssue::TooLong,
                |error| error == Error::ValueTooLong,
                |overflow| assign_character(bytes.clone(), target, overflow, assignment),
            )
        }
        ScalarView::Binary(bytes, _) if target_type.id() == LogicalTypeId::Varbinary => {
            let target = target_type.as_binary().ok_or(Error::TypeMismatch)?;
            if bytes.len() <= target.max_bytes as usize {
                return Ok(TypedValue::from_bytes(target_type, bytes)?);
            }
            apply_policy(
                context,
                AssignmentIssue::TooLong,
                |error| error == Error::ValueTooLong,
                |overflow| {
                    if overflow == OverflowPolicy::Error {
                        Err(Error::ValueTooLong)
                    } else {
                        Ok(TypedValue::binary(
                            bytes[..target.max_bytes as usize].into(),
                        ))
                    }
                },
            )
        }
        value if target_type.is_temporal() => {
            assign_temporal(value, target_type, context).map_err(|error| {
                match (error, context.assignment_site) {
                    (Error::InvalidTemporal | Error::UnexpectedTimeZoneTransition, Some(site)) => {
                        Error::Assignment(AssignmentDiagnostic {
                            site,
                            issue: AssignmentIssue::InvalidDateTime,
                        })
                    }
                    _ => error,
                }
            })
        }
        _ => Err(Error::TypeMismatch),
    }
    .and_then(|v| Ok(v.with_type(target_type)?))
}

fn apply_policy(
    context: EvalContext<'_>,
    issue: AssignmentIssue,
    is_conversion_issue: impl FnOnce(Error) -> bool,
    convert: impl Fn(OverflowPolicy) -> Result<TypedValue, Error>,
) -> Result<TypedValue, Error> {
    let error = match convert(OverflowPolicy::Error) {
        Ok(value) => return Ok(value),
        Err(error) => error,
    };
    let Some(site) = context
        .assignment_site
        .filter(|_| is_conversion_issue(error))
    else {
        return Err(error);
    };
    let diagnostic = AssignmentDiagnostic { site, issue };
    if context.assignment_mode.strict {
        return Err(Error::Assignment(diagnostic));
    }
    let value = convert(OverflowPolicy::Clamp)?;
    if let Some(warning) = context.warning {
        warning(Warning::Assignment(diagnostic));
    }
    Ok(value)
}

fn assign_temporal(
    input: ScalarView<'_>,
    target: &LogicalType,
    context: EvalContext<'_>,
) -> Result<TypedValue, Error> {
    let policy = context.assignment_mode;
    let mode = if policy.truncate_fraction {
        FractionalSecondsMode::Truncate
    } else {
        FractionalSecondsMode::Round
    };
    let temporal = match input {
        ScalarView::Null(_) => return Ok(TypedValue::NULL),
        ScalarView::Temporal(value, _) => Some(value),
        ScalarView::Binary(bytes, _) | ScalarView::Text(bytes, _, _) => {
            let full = sql_types::LogicalType::check_fractional_seconds(6).unwrap();
            canonical_datetime(bytes, full, mode)
        }
        _ => return Err(Error::TypeMismatch),
    };
    let zero = match target.id() {
        LogicalTypeId::DateTime => Temporal::DateTime(None),
        LogicalTypeId::Timestamp => Temporal::Timestamp(None),
        _ => return Err(Error::TypeMismatch),
    };
    let converted = temporal
        .ok_or(row_data::Error::InvalidTemporal)
        .and_then(|temporal| {
            temporal
                .assign(
                    target.id(), target.fractional_seconds_precision().unwrap_or(0),
                    mode,
                    DateRepresentation::Epoch,
                    context.temporal(),
                    OverflowPolicy::Error,
                )?
                .ok_or(row_data::Error::InvalidTemporal)
        });
    match converted {
        Ok(value) if value == zero && policy.strict && policy.reject_zero_dates => {
            Err(Error::InvalidTemporal)
        }
        Ok(value) => Ok(TypedValue::temporal(value).with_type(target)?),
        Err(row_data::Error::InvalidTemporal | row_data::Error::UnexpectedTimeZoneTransition)
            if !policy.strict =>
        {
            Ok(TypedValue::temporal(zero).with_type(target)?)
        }
        Err(error) => Err(error.into()),
    }
}
