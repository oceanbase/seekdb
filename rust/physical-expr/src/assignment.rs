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
    evaluate::{assign_character, cast_integer}, Error, EvalContext, ScalarValue,
    ScalarValueView, Warning,
};
use sql_types::{Oid, SqlType};
use values::OverflowPolicy;

#[derive(Clone, Copy)]
pub struct AssignmentMode {
    pub strict: bool,
}

impl Default for AssignmentMode {
    fn default() -> Self {
        Self { strict: true }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AssignmentSite {
    pub column: u64,
    pub row: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AssignmentIssue {
    OutOfRange(sql_types::IntegerWidth),
    TooLong,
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
    source_type: &SqlType,
    target_type: &SqlType,
    context: &EvalContext<'_>,
) -> Result<ScalarValue, Error> {
    // An identical integral declaration only needs a domain check. The
    // signed payload needs neither a second range conversion nor rebuilding.
    if source_type == target_type && target_type.integer_width().is_some() {
        return Ok(value.with_type(target_type)?);
    }
    if target_type.range_subtype().is_some() || target_type.is_composite() || target_type.record_fields().is_some() || target_type.record_element().is_some() || target_type.is_named_enum() || target_type.is_blob() {
        value.validate_type(target_type)?;
        return Ok(value);
    }
    let source = value.view(source_type)?;
    let result = match source {
        ScalarValueView::Null(_) => Ok(ScalarValue::NULL),
        _ if target_type.oid() == sql_types::Oid::BOOL => Ok(value),
        _ if matches!(target_type.oid(), Oid::BPCHAR_ARRAY | Oid::VARCHAR_ARRAY | Oid::NUMERIC_ARRAY)
            && target_type.typmod() > 4 =>
        {
            let text = crate::postgres::render(&value, source_type.base_type().oid())?;
            crate::postgres::input(text, target_type.oid(), target_type.typmod())
        }
        _ if let Some(target) = target_type.integer_width() => apply_policy(
            context,
            AssignmentIssue::OutOfRange(target),
            |error| {
                matches!(
                    error,
                    Error::SignedOutOfRange { .. }
                        | Error::IntegerDomainOutOfRange
                        | Error::FloatOutOfRange
                )
            },
            |overflow| cast_integer(target, source, overflow),
        ),
        ScalarValueView::Text { collation, .. }
            if target_type
                .text_collation()
                .is_none_or(|rule| rule.charset() != collation.charset()) =>
        {
            Err(Error::TypeMismatch)
        }
        ScalarValueView::Text { .. } if target_type.is_text_lob() => apply_policy(
            context,
            AssignmentIssue::TooLong,
            |error| *error == Error::ValueTooLong,
            |overflow| crate::evaluate::assign_text(source, target_type, overflow),
        ),
        ScalarValueView::Text { .. } if target_type.max_chars().is_some() => {
            let bytes = value.into_bytes()?;
            apply_policy(
                context,
                AssignmentIssue::TooLong,
                |error| *error == Error::ValueTooLong,
                |overflow| assign_character(bytes.clone(), target_type, overflow),
            )
        }
        ScalarValueView::Text { .. } if target_type.builtin().is_some() => Ok(value),
        ScalarValueView::Binary { bytes, .. } if matches!(target_type.oid(), Oid::BIT | Oid::VARBIT) => {
            sql_function::conversion::check_bit_length(bytes.len(), target_type)?;
            Ok(value)
        }
        ScalarValueView::Binary { .. } if target_type == &Oid::BYTEA.sql_type() => Ok(value),
        ScalarValueView::Binary { bytes, .. } if target_type.is_varbinary() => {
            let target = target_type.binary_width().ok_or(Error::TypeMismatch)?;
            if bytes.len() <= target as usize {
                return Ok(ScalarValue::from_bytes(target_type, bytes)?);
            }
            apply_policy(
                context,
                AssignmentIssue::TooLong,
                |error| *error == Error::ValueTooLong,
                |overflow| {
                    if overflow == OverflowPolicy::Error {
                        Err(Error::ValueTooLong)
                    } else {
                        Ok(ScalarValue::binary(bytes[..target as usize].into()))
                    }
                },
            )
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
    }?;
    result.validate_type(target_type)?;
    Ok(result)
}

fn apply_policy(
    context: &EvalContext<'_>,
    issue: AssignmentIssue,
    is_conversion_issue: impl FnOnce(&Error) -> bool,
    convert: impl Fn(OverflowPolicy) -> Result<ScalarValue, Error>,
) -> Result<ScalarValue, Error> {
    let error = match convert(OverflowPolicy::Error) {
        Ok(value) => return Ok(value),
        Err(error) => error,
    };
    let Some(site) = context
        .assignment_site
        .filter(|_| is_conversion_issue(&error))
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
