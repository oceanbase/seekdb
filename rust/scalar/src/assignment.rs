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
    assign_character, cast_integer, CharacterAssignment, Error, EvalContext, ScalarValue,
    ScalarValueView, Warning,
};
use types::LogicalType;
use values::{OverflowPolicy, Temporal};

#[derive(Clone, Copy)]
pub struct AssignmentMode {
    pub strict: bool,
    pub truncate_fraction: bool,
}

impl Default for AssignmentMode {
    fn default() -> Self {
        Self {
            strict: true,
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
    DateTimeOutOfRange,
    TypeMismatch,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
#[error("assignment failed at {site:?}: {issue:?}")]
pub struct AssignmentDiagnostic {
    pub site: AssignmentSite,
    pub issue: AssignmentIssue,
}

pub(super) fn apply(
    value: ScalarValue,
    target_type: &LogicalType,
    context: EvalContext<'_>,
) -> Result<ScalarValue, Error> {
    match value.view() {
        ScalarValueView::Null(_) => Ok(ScalarValue::NULL),
        _ if let Some(target) = target_type.integer_width() => apply_policy(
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
        ScalarValueView::Text { collation, .. }
            if target_type
                .text_collation()
                .is_none_or(|rule| rule.charset() != collation.charset()) =>
        {
            Err(Error::TypeMismatch)
        }
        ScalarValueView::Text { bytes, .. } if target_type.is_text_lob() => apply_policy(
            context,
            AssignmentIssue::TooLong,
            |error| error == Error::ValueTooLong,
            |overflow| crate::assign_text(bytes, target_type, overflow),
        ),
        ScalarValueView::Text { .. } if target_type.max_chars().is_some() => {
            let bytes = value.into_bytes()?;
            let assignment = if target_type.is_char() {
                CharacterAssignment::Fixed { pad: false }
            } else {
                CharacterAssignment::Varying
            };
            apply_policy(
                context,
                AssignmentIssue::TooLong,
                |error| error == Error::ValueTooLong,
                |overflow| assign_character(bytes.clone(), target_type, overflow, assignment),
            )
        }
        ScalarValueView::Text { .. } if target_type.builtin().is_some() => Ok(value),
        ScalarValueView::Binary { .. }
            if target_type == &types::postgres::Builtin::Bytea.logical_type() =>
        {
            Ok(value)
        }
        ScalarValueView::Binary { bytes, .. } if target_type.is_varbinary() => {
            let target = target_type.binary_width().ok_or(Error::TypeMismatch)?;
            if bytes.len() <= target as usize {
                return Ok(ScalarValue::from_bytes(target_type, bytes)?);
            }
            apply_policy(
                context,
                AssignmentIssue::TooLong,
                |error| error == Error::ValueTooLong,
                |overflow| {
                    if overflow == OverflowPolicy::Error {
                        Err(Error::ValueTooLong)
                    } else {
                        Ok(ScalarValue::binary(bytes[..target as usize].into()))
                    }
                },
            )
        }
        value if target_type.is_temporal() => {
            assign_temporal(value, target_type, context).map_err(|error| {
                match (error, context.assignment_site) {
                    (Error::TemporalOutOfRange | Error::UnexpectedTimeZoneTransition, Some(site)) => {
                        Error::Assignment(AssignmentDiagnostic { site, issue: AssignmentIssue::DateTimeOutOfRange })
                    }
                    (Error::InvalidTemporal, Some(site)) => {
                        Error::Assignment(AssignmentDiagnostic {
                            site,
                            issue: AssignmentIssue::InvalidDateTime,
                        })
                    }
                    _ => error,
                }
            })
        }
        // Only an incompatible value at a write site is a client error.
        // A mismatch in an internal expression remains an executor failure.
        _ => Err(match context.assignment_site {
            Some(site) => Error::Assignment(AssignmentDiagnostic {
                site,
                issue: AssignmentIssue::TypeMismatch,
            }),
            None => Error::TypeMismatch,
        }),
    }
    .and_then(|v| Ok(v.with_type(target_type)?))
}

fn apply_policy(
    context: EvalContext<'_>,
    issue: AssignmentIssue,
    is_conversion_issue: impl FnOnce(Error) -> bool,
    convert: impl Fn(OverflowPolicy) -> Result<ScalarValue, Error>,
) -> Result<ScalarValue, Error> {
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

pub(super) fn assign_temporal(
    input: ScalarValueView<'_>,
    target: &LogicalType,
    context: EvalContext<'_>,
) -> Result<ScalarValue, Error> {
    let temporal = match input {
        ScalarValueView::Null(_) => return Ok(ScalarValue::null(target.clone())),
        ScalarValueView::Temporal { value, .. } => value,
        ScalarValueView::Binary { bytes, .. } | ScalarValueView::Text { bytes, .. } => {
            // Parse at full precision before rounding once to the target.
            // A timestamp literal denotes local time until assignment.
            let input = if target.is_datetime() || target.is_timestamp() {
                LogicalType::datetime(6)
            } else if target.is_time() {
                LogicalType::time(6)
            } else {
                Some(target.clone())
            }
            .ok_or(Error::TypeMismatch)?;
            Temporal::parse_canonical_literal(bytes, &input)?
        }
        _ => return Err(Error::TypeMismatch),
    };
    let precision = target.fractional_seconds_precision().unwrap_or(0);
    match temporal.assign(target, context.temporal())? {
        Some(value) => Ok(ScalarValue::temporal_at(value, precision)?),
        None => Ok(ScalarValue::null(target.clone())),
    }
}
