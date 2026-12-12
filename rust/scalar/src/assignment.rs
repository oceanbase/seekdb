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
    CharacterAssignment, Error, EvalContext, Value, ValueRef, Warning, assign_character,
    canonical_datetime, cast_integer,
};
use row_data::{DateRepresentation, FractionalSecondsMode, OverflowPolicy, Temporal};
use sql_types::{FractionalSecondsPrecision, SqlCollation, SqlType, TemporalType};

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
    value: Value,
    target_type: SqlType,
    context: EvalContext<'_>,
) -> Result<Value, Error> {
    match (value, target_type) {
        (Value::Null, _) => Ok(Value::Null),
        (Value::Signed(value @ (0 | 1)), SqlType::Domain(kind @ sql_types::DomainType::Boolean)) =>
            crate::domain::assign(kind, if value == 1 { b"t" } else { b"f" }),
        (Value::Signed(value), SqlType::Domain(kind @ sql_types::DomainType::Money)) =>
            crate::domain::assign(kind, value.to_string().as_bytes()),
        (Value::Text(bytes, _), SqlType::Domain(kind)) => crate::domain::assign(kind, &bytes),
        (value, SqlType::Integer(target)) => apply_policy(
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
            |overflow| match &value {
                Value::Text(bytes, _) => {
                    let text = std::str::from_utf8(bytes).map_err(|_| Error::DataTruncated)?.trim_ascii();
                    let integer = match text.parse::<i128>() {
                        Ok(value) => value,
                        Err(error) => match error.kind() {
                            std::num::IntErrorKind::PosOverflow => i128::MAX,
                            std::num::IntErrorKind::NegOverflow => i128::MIN,
                            _ => return Err(Error::DataTruncated),
                        },
                    };
                    super::exact_to_integer(target, integer, overflow)
                }
                _ => cast_integer(target, &value, overflow),
            },
        ),
        (Value::Text(bytes, source), SqlType::Varchar(target) | SqlType::Char(target))
            if matches!(
                (target.text.collation, source.collation),
                (SqlCollation::Supported(_), SqlCollation::Supported(_))
            ) =>
        {
            let assignment = if matches!(target_type, SqlType::Char(_)) {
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
        (Value::Binary(bytes), SqlType::Varbinary(target))
            if bytes.len() <= target.max_bytes as usize =>
        {
            Ok(Value::Binary(bytes))
        }
        (Value::Binary(bytes), SqlType::Varbinary(target)) => apply_policy(
            context,
            AssignmentIssue::TooLong,
            |error| error == Error::ValueTooLong,
            |overflow| {
                if overflow == OverflowPolicy::Error {
                    Err(Error::ValueTooLong)
                } else {
                    Ok(Value::Binary(bytes[..target.max_bytes as usize].into()))
                }
            },
        ),
        (value, SqlType::Temporal(target)) => assign_temporal(value.as_ref(), target, context)
            .map_err(|error| match (error, context.assignment_site) {
                (Error::InvalidTemporal | Error::UnexpectedTimeZoneTransition, Some(site)) => {
                    Error::Assignment(AssignmentDiagnostic {
                        site,
                        issue: AssignmentIssue::InvalidDateTime,
                    })
                }
                _ => error,
            }),
        _ => Err(Error::TypeMismatch),
    }
}

fn apply_policy(
    context: EvalContext<'_>,
    issue: AssignmentIssue,
    is_conversion_issue: impl FnOnce(Error) -> bool,
    convert: impl Fn(OverflowPolicy) -> Result<Value, Error>,
) -> Result<Value, Error> {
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
    input: ValueRef<'_>,
    target: TemporalType,
    context: EvalContext<'_>,
) -> Result<Value, Error> {
    let policy = context.assignment_mode;
    let mode = if policy.truncate_fraction {
        FractionalSecondsMode::Truncate
    } else {
        FractionalSecondsMode::Round
    };
    let temporal = match input {
        ValueRef::Null => return Ok(Value::Null),
        ValueRef::Temporal(value) => Some(value),
        ValueRef::Text(bytes, _) if bytes.eq_ignore_ascii_case(b"epoch") => Some(Temporal::DateTime(Some(0))),
        ValueRef::Binary(bytes) | ValueRef::Text(bytes, _) => {
            let full = FractionalSecondsPrecision::new(6).unwrap();
            canonical_datetime(bytes, full, mode)
        }
        _ => return Err(Error::TypeMismatch),
    };
    let zero = match target {
        TemporalType::Date => Temporal::Date(None),
        TemporalType::DateTime(_) => Temporal::DateTime(None),
        TemporalType::Timestamp(_) => Temporal::Timestamp(None),
        _ => return Err(Error::TypeMismatch),
    };
    let converted = temporal
        .ok_or(row_data::Error::InvalidTemporal)
        .and_then(|temporal| {
            temporal
                .assign(
                    target,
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
        Ok(value) => Ok(Value::Temporal(value)),
        Err(row_data::Error::InvalidTemporal | row_data::Error::UnexpectedTimeZoneTransition)
            if !policy.strict =>
        {
            Ok(Value::Temporal(zero))
        }
        Err(error) => Err(error.into()),
    }
}
