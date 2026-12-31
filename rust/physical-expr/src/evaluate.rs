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

//! SQL value operations. Selection, operand demand and function dispatch
//! belong to ColumnEvaluation.

use super::{
    diagnostic_value, postgres, record, ColumnEvaluation, Error, EvalContext, FunctionAssertion,
    FunctionNotice, Warning,
};
use charset::{EncodingError, TextCollation};
use sql_function::{conversion, FunctionContext};
use sql_types::{
    postgres::{routines::SessionFunction, Comparison, NoticeArgument},
    IntegerWidth, Oid, SqlType,
};
use std::{cmp::Ordering, sync::Arc};
use values::{Decimal, OverflowPolicy, ScalarValue, ScalarValueView, Truth};

pub(super) fn compare_with_collation(
    left: ScalarValueView<'_>,
    right: ScalarValueView<'_>,
    collation: Option<TextCollation>,
) -> Result<Ordering, Error> {
    if let (Some(a), Some(b)) = (postgres::jsonb_bytes(left), postgres::jsonb_bytes(right)) {
        return json::postgres::compare(
            std::str::from_utf8(a).map_err(|_| Error::InvalidText)?,
            std::str::from_utf8(b).map_err(|_| Error::InvalidText)?,
        )
        .map_err(|_| Error::InvalidText);
    }
    Ok(match collation {
        Some(rule) => left.compare_text(right, rule)?,
        None => left.compare(right)?,
    })
}

pub(super) fn compare_choice(
    left: ScalarValueView<'_>,
    right: ScalarValueView<'_>,
    collation: Option<TextCollation>,
) -> Result<Ordering, Error> {
    use ScalarValueView::{Decimal as DecimalValue, Float32, Float64, Signed};
    Ok(match (left, right) {
        (Float32 { .. } | Float64 { .. }, _) | (_, Float32 { .. } | Float64 { .. }) => {
            ScalarValueView::float64(left.to_double()?)
                .compare(ScalarValueView::float64(right.to_double()?))?
        }
        (Signed { value, .. }, DecimalValue { value: decimal, .. }) => {
            Decimal::from_integer(i128::from(value)).compare(decimal)
        }
        (DecimalValue { .. }, Signed { .. }) => compare_choice(right, left, collation)?.reverse(),
        _ => compare_with_collation(left, right, collation)?,
    })
}

pub(super) fn cast_integer(
    target: IntegerWidth,
    value: ScalarValueView<'_>,
    overflow: OverflowPolicy,
) -> Result<ScalarValue, Error> {
    Ok(conversion::cast_integer(target, value, overflow)?)
}

fn decimal_operand(value: ScalarValueView<'_>) -> Result<std::borrow::Cow<'_, Decimal>, Error> {
    use std::borrow::Cow;
    match value {
        ScalarValueView::Decimal { value, .. } => Ok(Cow::Borrowed(value)),
        ScalarValueView::Signed { value, .. } => {
            Ok(Cow::Owned(Decimal::from_integer(i128::from(value))))
        }
        _ => Err(Error::TypeMismatch),
    }
}

pub(super) fn native_comparison(
    operation: Comparison,
    collation: Option<TextCollation>,
    left: &ScalarValue,
    right: ScalarValue,
    left_type: &SqlType,
    right_type: &SqlType,
    context: EvalContext<'_>,
) -> Result<Truth, Error> {
    if left.is_null() || right.is_null() {
        return Ok(if operation == Comparison::NullSafeEq {
            Truth::from(left.is_null() && right.is_null())
        } else {
            Truth::Unknown
        });
    }
    let ordering = if let Some(fields) = left_type.record_fields() {
        record::anonymous_order(
            left.as_bytes()?.ok_or(Error::TypeMismatch)?,
            right.as_bytes()?.ok_or(Error::TypeMismatch)?,
            fields,
            left.nested_records(),
            right.nested_records(),
        )?
    } else if left_type.is_composite() && right_type.is_composite() {
        let types = context
            .functions
            .services
            .composite_types(left_type.oid())?;
        if left_type.oid() != right_type.oid() {
            let other = context
                .functions
                .services
                .composite_types(right_type.oid())?;
            if let Some(report) =
                sql_function::record_mismatch(types.iter(), other.iter(), &|oid| {
                    Ok::<_, Error>(oid.display_name().to_string())
                })?
            {
                return Err(Error::Function(Box::new(report)));
            }
        }
        record::field_order(
            left.as_bytes()?.ok_or(Error::TypeMismatch)?,
            right.as_bytes()?.ok_or(Error::TypeMismatch)?,
            types.iter(),
        )?
    } else {
        compare_choice(left.view(left_type)?, right.view(right_type)?, collation)?
    };
    Ok(Truth::from(operation.test(ordering)))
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

pub(super) fn assign_floating(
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

pub(super) fn assign_character(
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

pub(super) fn assign_text(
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
pub(super) fn convert_charset(
    value: ScalarValue,
    source_type: &SqlType,
    target: TextCollation,
    context: EvalContext<'_>,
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

pub(super) fn text_result(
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

impl FunctionAssertion {
    pub(super) fn check<'a>(&'a self, inputs: &ColumnEvaluation<'a>) -> Result<(), Error> {
        if inputs.value(&self.condition)?.as_i64()? == Some(1) {
            return Ok(());
        }
        let message = self
            .message
            .as_ref()
            .map(|msg| inputs.value(msg))
            .transpose()?;
        let message = match message
            .as_ref()
            .map(ScalarValue::as_bytes)
            .transpose()?
            .flatten()
        {
            Some(bytes) => String::from_utf8_lossy(bytes).into_owned(),
            None => "assertion failed".to_owned(),
        };
        Err(Error::Function(Box::new(sql_error::Diagnostic::error(
            sql_error::SqlState::ASSERT_FAILURE,
            message,
        ))))
    }
}

impl FunctionNotice {
    pub fn render(
        &self,
        inputs: &[ScalarValue],
        functions: Option<FunctionContext<'_>>,
    ) -> Result<String, Error> {
        let mut text = self.parts[0].clone();
        for (arg, suffix) in self.arguments.iter().zip(&self.parts[1..]) {
            let setting;
            let (value, ty) = match arg {
                NoticeArgument::Input((i, ty)) => (inputs.get(*i).ok_or(Error::MissingInput)?, *ty),
                NoticeArgument::RowJson {
                    input: (i, _),
                    fields,
                } => {
                    let input = inputs.get(*i).ok_or(Error::MissingInput)?;
                    if let Some(bytes) = input.as_bytes()? {
                        text.push_str(&record::json(bytes, fields)?);
                    } else {
                        text.push_str("<NULL>");
                    }
                    text.push_str(suffix);
                    continue;
                }
                NoticeArgument::Setting(key) => {
                    let name = ScalarValue::binary(key.as_bytes().to_vec().into());
                    setting = functions
                        .ok_or(Error::MissingInput)?
                        .call_service(SessionFunction::CurrentSetting, &[name])?;
                    (&setting, Oid::TEXT)
                }
            };
            if value.is_null() {
                text.push_str("<NULL>");
            } else {
                text.push_str(&diagnostic_value(value, ty)?);
            }
            text.push_str(suffix);
        }
        Ok(text)
    }
}

pub(super) fn binary_cast(
    value: ScalarValue,
    input: &SqlType,
    result: &SqlType,
) -> Result<ScalarValue, Error> {
    let source = input.base_type();
    let target = result.base_type().oid();
    if value.is_null() || source.oid() == target {
        return Ok(value);
    }
    use sql_types::Oid;
    match (value.view(source)?, target) {
        (ScalarValueView::Signed { value, .. }, Oid::FLOAT4) if source.oid() == Oid::INT4 => {
            Ok(ScalarValue::float(f32::from_bits(value as u32)))
        }
        (ScalarValueView::Signed { value, .. }, Oid::FLOAT8) if source.oid() == Oid::INT8 => {
            Ok(ScalarValue::double(f64::from_bits(value as u64)))
        }
        (ScalarValueView::Float32 { value, .. }, Oid::INT4) => {
            Ok(ScalarValue::integer(value.to_bits() as i32))
        }
        (ScalarValueView::Float64 { value, .. }, Oid::INT8) => {
            Ok(ScalarValue::bigint(value.to_bits() as i64))
        }
        _ => Err(Error::TypeMismatch),
    }
}

pub(super) fn assign_decimal(
    value: ScalarValue,
    input: &SqlType,
    target: &SqlType,
    overflow: OverflowPolicy,
    context: EvalContext<'_>,
) -> Result<ScalarValue, Error> {
    let mode = match overflow {
        OverflowPolicy::Error => values::decimal::AssignmentMode::Strict,
        OverflowPolicy::Clamp => values::decimal::AssignmentMode::Clamp,
    };
    if mode == values::decimal::AssignmentMode::Strict && target.numeric_spec().is_some() {
        return Ok(conversion::convert_value(
            &context.functions,
            value,
            input,
            target,
        )?);
    }
    let view = value.view(input)?;
    let source = match view {
        ScalarValueView::Null(_) => None,
        ScalarValueView::Text { .. }
        | ScalarValueView::Float32 { .. }
        | ScalarValueView::Float64 { .. }
            if target.is_dynamic_numeric() =>
        {
            return Ok(conversion::convert_value(
                &context.functions,
                value,
                input,
                target,
            )?);
        }
        ScalarValueView::Float32 { .. } | ScalarValueView::Float64 { .. } => {
            return values::decimal::assign_floating_decimal(view.to_double()?, target, mode)
                .map_err(Error::Decimal)
                .and_then(|value| Ok(ScalarValue::decimal_with_type(target, value)?));
        }
        _ => Some(decimal_operand(view)?),
    };
    let context = values::decimal::AssignmentContext {
        mode,
        warn_on_truncation: false,
    };
    let assignment = values::decimal::assign_decimal(source.as_deref(), target, context);
    match assignment.value.map_err(Error::Decimal)? {
        Some(value) => Ok(ScalarValue::decimal_with_type(target, value)?),
        None => Ok(ScalarValue::NULL),
    }
}

pub(super) fn invalid_attribute(number: i16, current: Option<Oid>, result: &SqlType) -> Error {
    use sql_error::{Diagnostic, SqlState};
    let diagnostic = if let Some(actual) = current {
        let mut report = Diagnostic::error(
            SqlState::DATATYPE_MISMATCH,
            format!("attribute {number} of type record has wrong type"),
        );
        report.detail = Some(format!(
            "Table has type {}, but query expects {}.",
            actual.display_name(),
            result.oid().display_name()
        ));
        report
    } else {
        Diagnostic::error(
            SqlState::UNDEFINED_COLUMN,
            format!("attribute {number} of type record has been dropped"),
        )
    };
    Error::Function(Box::new(diagnostic))
}

pub(super) fn timestamp(
    utc: bool,
    precision: sql_types::FractionalSecondsPrecision,
    context: EvalContext<'_>,
) -> Result<ScalarValue, Error> {
    let timestamp = context.statement_timestamp.ok_or(Error::MissingInput)?;
    let offset = if utc {
        0
    } else {
        context
            .functions
            .services
            .time_zone()
            .map(|zone| zone.offset_at_utc(timestamp.div_euclid(1_000_000)))
            .transpose()?
            .unwrap_or(0)
    };
    let micros = timestamp
        .checked_add(i64::from(offset) * 1_000_000)
        .ok_or(Error::TemporalFieldOverflow)?;
    sql_types::postgres::timestamp::from_unix(micros)
        .and_then(|n| sql_types::postgres::timestamp::round(n, i32::from(precision.digits())))
        .map(ScalarValue::bigint)
        .ok_or(Error::TemporalFieldOverflow)
}

pub(super) fn range(
    arguments: &[ScalarValue],
    result: &SqlType,
    context: EvalContext<'_>,
) -> Result<ScalarValue, Error> {
    let (lo, hi, bounds) = match arguments {
        [] => return Ok(postgres::text("empty".into())),
        [lo, hi] => (lo, hi, &b"[)"[..]),
        [lo, hi, flags] => (lo, hi, flags.as_bytes()?.ok_or(Error::InvalidText)?),
        _ => return Err(Error::InvalidText),
    };
    // Query execution can check a domain before constructing even an
    // empty range. Standalone row programs use the relation's checks.
    if let Some(domain) = result.range_subtype().filter(|id| *id != Oid::INT4) {
        let function = sql_types::postgres::routines::SessionFunction::DomainInput(domain, None);
        for value in [lo, hi] {
            context
                .functions
                .services
                .session_value(function, std::slice::from_ref(value), &context.functions)
                .transpose()?;
        }
    }
    let text = sql_types::postgres::make_integer_range(lo.as_i64()?, hi.as_i64()?, bounds)
        .map_err(|message| {
            Error::Function(Box::new(sql_error::Diagnostic::error(
                sql_error::SqlState::INVALID_PARAMETER_VALUE,
                message,
            )))
        })?;
    Ok(postgres::text(text))
}

pub(super) fn array_access(
    value: ScalarValue,
    item: ScalarValue,
    array: &SqlType,
    slot: Option<usize>,
    ty: Oid,
    membership: bool,
    context: EvalContext<'_>,
) -> Result<ScalarValue, Error> {
    if let Some(element) = array.base_type().enum_element() {
        let (Some(raw), Some(n)) = (value.as_bytes()?, item.as_i64()?) else {
            return Ok(ScalarValue::NULL);
        };
        let literal = std::str::from_utf8(raw).map_err(|_| Error::InvalidText)?;
        let parsed = sql_types::postgres::Array::parse(literal, Oid::TEXT_ARRAY)
            .ok_or(Error::InvalidText)?;
        if parsed.dimensions.len() != 1 {
            return Ok(ScalarValue::NULL);
        }
        let Some(id) = n
            .checked_sub(i64::from(parsed.lower()))
            .and_then(|offset| usize::try_from(offset).ok())
            .and_then(|i| parsed.elements.get(i))
            .and_then(Option::as_ref)
        else {
            return Ok(ScalarValue::NULL);
        };
        return Ok(ScalarValue::named_enum(
            element.base_type(),
            Oid(id.parse().map_err(|_| Error::InvalidText)?),
        )?);
    }

    if let Some(slot) = slot.filter(|_| membership) {
        context
            .state
            .array_membership
            .lookup(slot, ty, &value, &item)
    } else {
        postgres::array_access(ty, &value, &item, membership)
    }
}

pub(super) fn assign_binary(
    value: ScalarValue,
    input: &SqlType,
    max_bytes: u32,
    overflow: OverflowPolicy,
) -> Result<ScalarValue, Error> {
    match value.view(input)? {
        ScalarValueView::Null(_) => Ok(value),
        ScalarValueView::Binary { bytes, .. } if bytes.len() <= max_bytes as usize => Ok(value),
        ScalarValueView::Binary { .. } if overflow == OverflowPolicy::Error => {
            Err(Error::ValueTooLong)
        }
        ScalarValueView::Binary { bytes, .. } => {
            Ok(ScalarValue::binary(Arc::from(&bytes[..max_bytes as usize])))
        }
        _ => Err(Error::TypeMismatch),
    }
}

pub(super) fn to_binary(value: ScalarValue, input: &SqlType) -> Result<ScalarValue, Error> {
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

pub(super) fn minmax_order(
    result: &SqlType,
    current: (&ScalarValue, &SqlType),
    prior: (&ScalarValue, &SqlType),
    collation: Option<TextCollation>,
) -> Result<Ordering, Error> {
    if result.oid() != Oid::RECORD_ARRAY {
        return compare_choice(
            current.0.view(current.1)?,
            prior.0.view(prior.1)?,
            collation,
        );
    }

    fn key(value: &ScalarValue) -> Result<(&ScalarValue, &[SqlType]), Error> {
        let types = value.record_array_types().ok_or_else(|| {
            Error::Function(Box::new(sql_error::Diagnostic::error(
                sql_error::SqlState::FEATURE_NOT_SUPPORTED,
                "record array comparison requires element descriptors",
            )))
        })?;
        Ok((value, types))
    }
    record::array_order(key(current.0)?, key(prior.0)?).map_err(|error| match error {
        Error::TypeMismatch => Error::Function(Box::new(sql_error::Diagnostic::error(
            sql_error::SqlState::DATATYPE_MISMATCH,
            "cannot compare record arrays with incompatible element types",
        ))),
        other => other,
    })
}

/// Rows are evaluated on demand; the next value can fail after startup.
pub type SetRows = Box<dyn Iterator<Item = Result<Vec<ScalarValue>, Error>> + Send>;
