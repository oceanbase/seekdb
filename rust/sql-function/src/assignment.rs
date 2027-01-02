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

//! SQL assignment and typmod enforcement. Ordinary expressions use an
//! explicit overflow policy. Writes can also report a row-specific warning.
use crate::{
    builtins::cast::{cast_integer, decimal_operand},
    conversion, FunctionContext, FunctionError as Error,
};
use charset::{CharacterSet, EncodingError, TextCollation};
use sql_types::{IntegerWidth, Oid, SqlType};
use std::sync::Arc;
use values::{OverflowPolicy, ScalarValue, ScalarValueView};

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

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AssignmentDiagnostic {
    pub site: AssignmentSite,
    pub issue: AssignmentIssue,
}

impl std::fmt::Display for AssignmentDiagnostic {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "assignment failed at {:?}: {:?}", self.site, self.issue)
    }
}
impl std::error::Error for AssignmentDiagnostic {}

pub enum Warning<'a> {
    InvalidEncoding {
        charset: CharacterSet,
        suffix: &'a [u8],
    },
    Assignment(AssignmentDiagnostic),
}

/// Only the caller owns the row, column and warning sink. A prepared
/// conversion never retains these between executions.
pub struct AssignmentContext<'a> {
    pub assignment_site: Option<AssignmentSite>,
    pub assignment_mode: AssignmentMode,
    pub warning: Option<&'a dyn Fn(Warning<'_>)>,
}

// Resolve write-site conversions once. A stored composite must not be
// decoded to validate the destination, especially after a layout change.
#[derive(Clone, Debug)]
pub struct Column {
    target: SqlType,
    action: ColumnAction,
}

#[derive(Clone, Copy, Debug)]
enum ColumnAction {
    Stored,
    Boolean,
    ArrayInput,
    Integer(IntegerWidth),
    Text,
    Character,
    Bits,
    Bytes,
    Binary,
    Other,
}

impl Column {
    pub fn target(&self) -> &SqlType {
        &self.target
    }

    pub fn bind(target: &SqlType) -> Self {
        use ColumnAction::*;
        let action = match target.oid() {
            _ if target.range_subtype().is_some()
                || target.is_composite()
                || target.record_fields().is_some()
                || target.record_element().is_some()
                || target.is_named_enum()
                || target.enum_element().is_some()
                || target.is_blob() =>
            {
                Stored
            }
            Oid::BOOL => Boolean,
            Oid::BPCHAR_ARRAY
            | Oid::VARCHAR_ARRAY
            | Oid::NUMERIC_ARRAY
            | Oid::BIT_ARRAY
            | Oid::VARBIT_ARRAY
                if target.typmod() >= 0 =>
            {
                ArrayInput
            }
            _ if let Some(width) = target.integer_width() => Integer(width),
            _ if target.is_text_lob() => Text,
            _ if target.max_chars().is_some() => Character,
            Oid::BIT | Oid::VARBIT => Bits,
            Oid::BYTEA if target == &Oid::BYTEA.sql_type() => Bytes,
            _ if target.is_varbinary() => Binary,
            _ => Other,
        };
        Self {
            target: target.clone(),
            action,
        }
    }

    fn apply(
        &self,
        value: ScalarValue,
        source_type: &SqlType,
        context: &AssignmentContext<'_>,
    ) -> Result<ScalarValue, Error> {
        use ColumnAction::*;
        let target = &self.target;
        if matches!(self.action, Stored) {
            value.validate_type(target)?;
            return Ok(value);
        }
        let source = value.view(source_type)?;
        let result = match (self.action, source) {
            (_, ScalarValueView::Null(_)) => ScalarValue::NULL,
            (Boolean, _) => value,
            (ArrayInput, _) => {
                let text = conversion::postgres_text(&value, source_type.base_type().oid())?;
                conversion::postgres_input(text, target.oid(), target.typmod())?
            }
            (Integer(width), _) => apply_policy(
                context,
                AssignmentIssue::OutOfRange(width),
                |error| {
                    matches!(
                        error,
                        Error::SignedOutOfRange { .. }
                            | Error::IntegerDomainOutOfRange
                            | Error::FloatOutOfRange
                    )
                },
                |overflow| cast_integer(width, source, overflow),
            )?,
            (_, ScalarValueView::Text { collation, .. })
                if target
                    .text_collation()
                    .is_none_or(|rule| rule.charset() != collation.charset()) =>
            {
                return Err(Error::TypeMismatch)
            }
            (Text, ScalarValueView::Text { .. }) => {
                apply_length_policy(context, |overflow| assign_text(source, target, overflow))?
            }
            (Character, ScalarValueView::Text { .. }) => {
                let bytes = value.into_bytes()?;
                apply_length_policy(context, |overflow| {
                    assign_character(bytes.clone(), target, overflow)
                })?
            }
            (_, ScalarValueView::Text { .. }) if target.builtin().is_some() => value,
            (Bits, ScalarValueView::Binary { bytes, .. }) => {
                conversion::check_bit_length(bytes.len(), target)?;
                value
            }
            (Bytes, ScalarValueView::Binary { .. }) => value,
            (Binary, ScalarValueView::Binary { bytes, .. }) => {
                let width = target.binary_width().ok_or(Error::TypeMismatch)?;
                apply_length_policy(context, |overflow| assign_binary(bytes, width, overflow))?
            }
            // Only a mismatch at a write site is a client-facing assignment error.
            _ => {
                return Err(match context.assignment_site {
                    Some(site) => Error::Assignment(AssignmentDiagnostic {
                        site,
                        issue: AssignmentIssue::TypeMismatch,
                    }),
                    None => Error::TypeMismatch,
                })
            }
        };
        result.validate_type(target)?;
        Ok(result)
    }
}

fn apply_length_policy(
    context: &AssignmentContext<'_>,
    convert: impl Fn(OverflowPolicy) -> Result<ScalarValue, Error>,
) -> Result<ScalarValue, Error> {
    apply_policy(
        context,
        AssignmentIssue::TooLong,
        |error| *error == Error::ValueTooLong,
        convert,
    )
}

fn apply_policy(
    context: &AssignmentContext<'_>,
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

fn assign_binary(bytes: &[u8], width: u32, overflow: OverflowPolicy) -> Result<ScalarValue, Error> {
    let end = width as usize;
    if bytes.len() > end && overflow == OverflowPolicy::Error {
        return Err(Error::ValueTooLong);
    }
    Ok(ScalarValue::binary(bytes[..bytes.len().min(end)].into()))
}

fn checked_floating_range(
    value: f64,
    min: f64,
    max: f64,
    overflow: OverflowPolicy,
) -> Result<f64, Error> {
    if value < min || value > max {
        if overflow == OverflowPolicy::Error {
            return Err(Error::FloatOutOfRange);
        }
        Ok(value.clamp(min, max))
    } else {
        Ok(value)
    }
}

fn assign_floating(
    value: ScalarValueView<'_>,
    target: &SqlType,
    overflow: OverflowPolicy,
) -> Result<ScalarValue, Error> {
    if value.is_null() {
        return Ok(ScalarValue::NULL);
    }
    let number = value.to_double()?;
    let single = target.oid() == Oid::FLOAT4;
    let max = if single {
        f64::from(f32::MAX)
    } else {
        f64::MAX
    };
    // An infinite source already has a valid IEEE representation. Only a
    // finite input that exceeds the destination range is an overflow.
    let nonfinite = match value {
        ScalarValueView::Float32 { value, .. } => !value.is_finite(),
        ScalarValueView::Float64 { value, .. } => !value.is_finite(),
        ScalarValueView::Decimal { value, .. } => !value.is_finite(),
        _ => false,
    };
    let number = if nonfinite {
        number
    } else {
        checked_floating_range(number, -max, max, overflow)?
    };
    let result = if single {
        ScalarValue::float(number as f32)
    } else {
        ScalarValue::double(number)
    };
    result.validate_type(target)?;
    Ok(result)
}

fn assign_character(
    bytes: Arc<[u8]>,
    target: &SqlType,
    overflow: OverflowPolicy,
) -> Result<ScalarValue, Error> {
    let width = target.max_chars().ok_or(Error::TypeMismatch)? as usize;
    let cs = target
        .text_collation()
        .ok_or(Error::TypeMismatch)?
        .charset();
    let pad = target.is_char();
    if !pad && bytes.len() <= width {
        return Ok(ScalarValue::bytes(target, bytes)?);
    }
    let (end, chars) = cs
        .prefix_by_chars(&bytes, width)
        .map_err(|_| Error::TypeMismatch)?;
    if end < bytes.len()
        && overflow == OverflowPolicy::Error
        && (width == 0 || !cs.trim_end_spaces(&bytes[end..]).is_empty())
    {
        return Err(Error::ValueTooLong);
    }
    let bytes = if pad && chars < width {
        let mut padded = bytes[..end].to_vec();
        cs.append_spaces(&mut padded, width - chars)
            .map_err(|_| Error::StringTooLong)?;
        Arc::from(padded)
    } else if end != bytes.len() {
        Arc::from(&bytes[..end])
    } else {
        bytes
    };
    Ok(ScalarValue::bytes(target, bytes)?)
}

fn assign_text(
    value: ScalarValueView<'_>,
    target: &SqlType,
    overflow: OverflowPolicy,
) -> Result<ScalarValue, Error> {
    let cs = target
        .text_collation()
        .ok_or(Error::TypeMismatch)?
        .charset();
    let limit = target.max_bytes().ok_or(Error::TypeMismatch)? as usize;
    let bytes = value.as_bytes()?.ok_or(Error::TypeMismatch)?;
    if bytes.len() <= limit {
        return Ok(value.into_owned().with_type(target)?);
    }
    let prefix = cs
        .prefix_by_bytes(bytes, limit)
        .map_err(|_| Error::TypeMismatch)?;
    if overflow == OverflowPolicy::Error && !cs.trim_end_spaces(&bytes[prefix.len()..]).is_empty() {
        return Err(Error::ValueTooLong);
    }
    Ok(ScalarValue::from_bytes(target, prefix)?)
}

/// SQL text is already validated. Binary input has no source encoding and
/// must be interpreted using the encoding requested by CONVERT USING.
pub(crate) fn convert_charset(
    value: ScalarValue,
    source_type: &SqlType,
    target: TextCollation,
    context: &AssignmentContext<'_>,
) -> Result<ScalarValue, Error> {
    let charset = target.charset();
    let bytes: Arc<[u8]> = match value.view(source_type)? {
        ScalarValueView::Null(_) => return Ok(ScalarValue::NULL),
        ScalarValueView::Signed { value, .. } => Arc::from(value.to_string().into_bytes()),
        ScalarValueView::Decimal { value, .. } => Arc::from(value.to_sql_text().into_bytes()),
        ScalarValueView::Text {
            collation, bytes, ..
        } => {
            let src = collation.charset();
            if src == charset {
                if source_type.is_varchar() {
                    return Ok(value);
                }
                value.into_bytes()?
            } else {
                src.convert_to(charset, bytes)
                    .map_err(|_| Error::TypeMismatch)?
                    .into()
            }
        }
        ScalarValueView::Binary { .. } => value.into_bytes()?,
        _ => return Err(Error::TypeMismatch),
    };
    match ScalarValue::text(bytes.clone(), target) {
        Ok(value) => Ok(value),
        Err(EncodingError::InvalidInput { valid_up_to }) => {
            if let Some(warn) = context.warning {
                warn(Warning::InvalidEncoding {
                    charset,
                    suffix: &bytes[valid_up_to..],
                });
            }
            Ok(ScalarValue::NULL)
        }
        Err(_) => Err(Error::TypeMismatch),
    }
}

pub fn text_result(
    value: ScalarValue,
    source_type: &SqlType,
    target: Option<TextCollation>,
) -> Result<ScalarValue, Error> {
    if !value.is_null()
        && target.is_some_and(|target| {
            !source_type
                .text_collation()
                .is_some_and(|rule| rule.charset() == target.charset())
        })
    {
        return Err(Error::TypeMismatch);
    }
    Ok(value)
}

/// Destination-specific actions selected when the expression is built.
#[derive(Clone, Debug)]
pub enum Assignment {
    Integer(IntegerWidth),
    Character(SqlType),
    Floating(SqlType),
    Text(SqlType),
    Binary(u32),
    Decimal(SqlType),
    Column(Column),
}

impl Assignment {
    pub fn bind(target: &SqlType) -> Option<Self> {
        Some(match target.oid() {
            Oid::INT2 | Oid::INT4 | Oid::INT8 => Self::Integer(target.integer_width()?),
            Oid::NUMERIC => Self::Decimal(target.clone()),
            Oid::FLOAT4 | Oid::FLOAT8 => Self::Floating(target.clone()),
            Oid::BPCHAR | Oid::VARCHAR if target.max_chars().is_some() => {
                Self::Character(target.clone())
            }
            Oid::TEXT if target.is_text_lob() => Self::Text(target.clone()),
            Oid::BYTEA if let Some(n) = target.max_bytes() => Self::Binary(n),
            Oid::BOOL | Oid::OID | Oid::REGPROC | Oid::REGTYPE | Oid::BYTEA => {
                Self::Column(Column::bind(target))
            }
            _ if target.is_text() => Self::Column(Column::bind(target)),
            _ => return None,
        })
    }

    pub(crate) fn apply(
        &self,
        value: ScalarValue,
        input: &SqlType,
        overflow: OverflowPolicy,
        functions: &FunctionContext<'_>,
        context: &AssignmentContext<'_>,
    ) -> Result<ScalarValue, Error> {
        match self {
            Self::Floating(target) => assign_floating(value.view(input)?, target, overflow),
            Self::Character(target) => match value.view(input)? {
                ScalarValueView::Null(_) => Ok(value),
                ScalarValueView::Text { collation, .. }
                    if target
                        .text_collation()
                        .is_some_and(|r| r.charset() == collation.charset()) =>
                {
                    assign_character(value.into_bytes()?, target, overflow)
                }
                _ => Err(Error::TypeMismatch),
            },
            Self::Text(target) => match value.view(input)? {
                value @ ScalarValueView::Null(_) => Ok(value.into_owned()),
                value @ ScalarValueView::Text { collation, .. }
                    if target
                        .text_collation()
                        .is_some_and(|r| r.charset() == collation.charset()) =>
                {
                    assign_text(value, target, overflow)
                }
                _ => Err(Error::TypeMismatch),
            },

            Self::Binary(width) => match value.view(input)? {
                ScalarValueView::Null(_) => Ok(value),
                ScalarValueView::Binary { bytes, .. } => assign_binary(bytes, *width, overflow),
                _ => Err(Error::TypeMismatch),
            },
            Self::Integer(target) => cast_integer(*target, value.view(input)?, overflow),
            Self::Column(column) => column.apply(value, input, context),
            Self::Decimal(target) => {
                let mode = match overflow {
                    OverflowPolicy::Error => values::decimal::AssignmentMode::Strict,
                    OverflowPolicy::Clamp => values::decimal::AssignmentMode::Clamp,
                };
                if mode == values::decimal::AssignmentMode::Strict
                    && target.numeric_spec().is_some()
                {
                    return conversion::convert_value(functions, value, input, target);
                }
                let view = value.view(input)?;
                let source = match view {
                    ScalarValueView::Null(_) => None,
                    ScalarValueView::Text { .. }
                    | ScalarValueView::Float32 { .. }
                    | ScalarValueView::Float64 { .. }
                        if target.is_dynamic_numeric() =>
                    {
                        return conversion::convert_value(functions, value, input, target);
                    }
                    ScalarValueView::Float32 { .. } | ScalarValueView::Float64 { .. } => {
                        return values::decimal::assign_floating_decimal(
                            view.to_double()?,
                            target,
                            mode,
                        )
                        .map_err(Error::Decimal)
                        .and_then(|value| Ok(ScalarValue::decimal_with_type(target, value)?));
                    }
                    _ => Some(decimal_operand(view)?),
                };
                let context = values::decimal::AssignmentContext {
                    mode,
                    warn_on_truncation: false,
                };
                let assignment =
                    values::decimal::assign_decimal(source.as_deref(), target, context);
                match assignment.value.map_err(Error::Decimal)? {
                    Some(value) => Ok(ScalarValue::decimal_with_type(target, value)?),
                    None => Ok(ScalarValue::NULL),
                }
            }
        }
    }
}
pub(crate) fn to_binary(value: ScalarValue, input: &SqlType) -> Result<ScalarValue, Error> {
    match value.view(input)? {
        ScalarValueView::Null(_)
        | ScalarValueView::Binary { .. }
        | ScalarValueView::Text { .. } => Ok(value),
        ScalarValueView::Signed { value, .. } => Ok(ScalarValue::binary(Arc::from(
            value.to_string().into_bytes(),
        ))),
        ScalarValueView::Decimal { value, .. } => Ok(ScalarValue::binary(Arc::from(
            value.to_sql_text().into_bytes(),
        ))),
        _ => Err(Error::TypeMismatch),
    }
}
