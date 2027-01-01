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
    call::{decode_text, encode_text},
    FunctionCall, FunctionContext, FunctionError,
};
use charset::TextCollation;
use sql_types::{
    postgres::{bytea_output, integer::{self, IntegerError}, routines::SessionFunction, Array, FloatText},
    IntegerWidth, Oid, SqlType,
};
use std::fmt::Write;
use values::Temporal;
use values::{Decimal, DecimalError, OverflowPolicy, ScalarValue, ScalarValueView};

pub fn cast_integer(
    target: IntegerWidth,
    value: ScalarValueView<'_>,
    overflow: OverflowPolicy,
) -> Result<ScalarValue, FunctionError> {
    SqlType::integer(target).ok_or(FunctionError::TypeMismatch)?;
    match value {
        ScalarValueView::Null(_) => Ok(ScalarValue::NULL),
        ScalarValueView::Text {
            bytes, collation, ..
        } => {
            let text =
                decode_text(bytes, collation).map_err(|_| FunctionError::InvalidIntegerText)?;
            let value = integer::signed(&text).map_err(|e| match e {
                IntegerError::Range => FunctionError::IntegerDomainOutOfRange,
                IntegerError::Syntax => FunctionError::InvalidIntegerLiteral(target, text.into_owned()),
            })?;
            exact_to_integer(target, value, overflow)
        }
        ScalarValueView::Signed { value, .. } => {
            exact_to_integer(target, i128::from(value), overflow)
        }
        ScalarValueView::Decimal { value, .. } => {
            if !value.is_finite() {
                let name = match target {
                    IntegerWidth::I16 => "smallint",
                    IntegerWidth::I32 => "integer",
                    _ => "bigint",
                };
                return Err(nonfinite_conversion(value, name));
            }
            exact_to_integer(target, value.round_to_i128_saturating(), overflow)
        }
        ScalarValueView::Float32 { value, .. } => {
            floating_to_integer(target, f64::from(value), overflow)
        }
        ScalarValueView::Float64 { value, .. } => floating_to_integer(target, value, overflow),
        _ => Err(FunctionError::TypeMismatch),
    }
}

pub(super) fn exact_to_integer(
    target: IntegerWidth,
    value: i128,
    overflow: OverflowPolicy,
) -> Result<ScalarValue, FunctionError> {
    let (min, max) = target.bounds();
    let clamped = value.clamp(min, max);
    if clamped != value && overflow == OverflowPolicy::Error {
        return Err(FunctionError::SignedOutOfRange {
            width: target,
            value,
        });
    }
    Ok(ScalarValue::signed_integer(target, clamped as i64)?)
}

fn floating_to_integer(
    target: IntegerWidth,
    value: f64,
    overflow: OverflowPolicy,
) -> Result<ScalarValue, FunctionError> {
    const I64_BOUND: f64 = 9_223_372_036_854_775_808.0;
    let rounded = value.round_ties_even();
    // A floating-point representation of INT64_MAX is exactly 2^63.
    if !(-I64_BOUND..=I64_BOUND).contains(&rounded) && overflow == OverflowPolicy::Error {
        return Err(FunctionError::FloatOutOfRange);
    }
    exact_to_integer(target, i128::from(rounded as i64), overflow)
}

pub(super) fn numeric_overflow(ty: &SqlType) -> FunctionError {
    use sql_error::{Diagnostic, SqlState};
    let code = SqlState::NUMERIC_VALUE_OUT_OF_RANGE;
    let Some(spec) = ty.numeric_spec() else {
        return FunctionError::Function(Box::new(Diagnostic::error(code, "value overflows numeric format")));
    };
    let mut report = Diagnostic::error(code, "numeric field overflow");
    let power = i32::from(spec.precision) - i32::from(spec.scale);
    let bound = if power == 0 { "1".into() } else { format!("10^{power}") };
    report.detail = Some(format!(
        "A field with precision {}, scale {} must round to an absolute value less than {bound}.",
        spec.precision, spec.scale,
    ));
    FunctionError::Function(Box::new(report))
}

fn decimal_operand(
    value: ScalarValueView<'_>,
) -> Result<std::borrow::Cow<'_, Decimal>, FunctionError> {
    use std::borrow::Cow;
    match value {
        ScalarValueView::Decimal { value, .. } => Ok(Cow::Borrowed(value)),
        ScalarValueView::Signed { value, .. } => {
            Ok(Cow::Owned(Decimal::from_integer(i128::from(value))))
        }
        _ => Err(FunctionError::TypeMismatch),
    }
}

pub(super) fn text(value: String) -> ScalarValue {
    ScalarValue::text(value.into_bytes().into(), TextCollation::C).expect("Rust strings are UTF-8")
}

pub fn validate_date(value: &str, order: sql_types::postgres::DateOrder) -> Result<(), FunctionError> {
    let literal = temporal_fields(value);
    // Relative keywords require a transaction clock. Resolve them on execution.
    if ["now", "today", "tomorrow", "yesterday"].iter().any(|word| literal.eq_ignore_ascii_case(word)) {
        return Ok(());
    }
    super::clock::date_input(literal, order).map(|_| ())
}

pub(super) fn temporal_fields(input: &str) -> &str {
    input.trim_matches(|c: char| c.is_ascii_whitespace()
        || (c.is_ascii_punctuation() && !matches!(c, '+' | '-' | '.')))
}

pub fn int4_range_error(error: sql_types::postgres::Int4RangeError) -> FunctionError {
    use sql_types::postgres::Int4RangeError;
    match error {
        Int4RangeError::Syntax { input, detail } => {
            let mut report = sql_error::Diagnostic::error(
                sql_error::SqlState::INVALID_TEXT_REPRESENTATION,
                format!(r#"malformed range literal: "{input}""#),
            );
            report.detail = Some(detail.into());
            FunctionError::Function(Box::new(report))
        }
        Int4RangeError::Bound { value, reason } => input_failure(Oid::INT4, &value, reason),
        Int4RangeError::Overflow => range_error("integer"),
        Int4RangeError::Reversed => FunctionError::Function(Box::new(sql_error::Diagnostic::error(
            sql_error::SqlState::DATA_EXCEPTION,
            "range lower bound must be less than or equal to range upper bound",
        ))),
    }
}

pub fn array_input_error(raw: &str, error: sql_types::postgres::ArrayInputError) -> FunctionError {
    use sql_error::{Diagnostic, SqlState};
    use sql_types::postgres::ArrayInputError::*;
    let report = match error {
        Malformed(detail) => {
            let mut d = Diagnostic::error(SqlState::INVALID_TEXT_REPRESENTATION,
                format!(r#"malformed array literal: "{raw}""#));
            d.detail = Some(detail.to_owned());
            d
        }
        Limit(message) => Diagnostic::error(SqlState::PROGRAM_LIMIT_EXCEEDED, message),
        Bounds => Diagnostic::error(SqlState::ARRAY_SUBSCRIPT_ERROR, "upper bound cannot be less than lower bound"),
        Element => return FunctionError::InvalidText,
    };
    FunctionError::Function(Box::new(report))
}

pub fn validate_array_syntax(raw: &str, ty: Oid) -> Result<(), FunctionError> {
    Array::try_visit(raw, ty, |_| Some(())).map(|_| ()).map_err(|e| array_input_error(raw, e))
}

pub fn postgres_input(
    value: String,
    target: Oid,
    modifier: i32,
) -> Result<ScalarValue, FunctionError> {
    let result = SqlType::from_catalog(target, modifier, target.default_collation())
        .ok_or(FunctionError::InvalidText)?;
    input_value(None, value, &result)
}

fn nonfinite_conversion(value: &Decimal, target: &str) -> FunctionError {
    let kind = if value.is_nan() { "NaN" } else { "infinity" };
    FunctionError::Function(Box::new(sql_error::Diagnostic::error(
        sql_error::SqlState::FEATURE_NOT_SUPPORTED,
        format!("cannot convert {kind} to {target}"),
    )))
}

pub(super) fn range_error(name: &str) -> FunctionError {
    FunctionError::Function(Box::new(sql_error::Diagnostic::error(
        sql_error::SqlState::NUMERIC_VALUE_OUT_OF_RANGE,
        format!("{name} out of range"),
    )))
}

pub(super) fn geometry_input_error(error: sql_types::postgres::PointError<'_>) -> FunctionError {
    use sql_types::postgres::PointError;
    match error {
        PointError::Syntax => FunctionError::InvalidText,
        PointError::InvalidLine(message) => FunctionError::Function(Box::new(sql_error::Diagnostic::error(
            sql_error::SqlState::INVALID_TEXT_REPRESENTATION, message,
        ))),
        PointError::Overflow | PointError::Underflow => FunctionError::Function(Box::new(sql_error::Diagnostic::error(
            sql_error::SqlState::NUMERIC_VALUE_OUT_OF_RANGE,
            if matches!(error, PointError::Overflow) { "value out of range: overflow" } else { "value out of range: underflow" },
        ))),
        PointError::Range(token) => FunctionError::Function(Box::new(sql_error::Diagnostic::error(
            sql_error::SqlState::NUMERIC_VALUE_OUT_OF_RANGE,
            format!(r#""{token}" is out of range for type double precision"#),
        ))),
    }
}

fn json_input<T>(
    context: Option<&FunctionContext<'_>>,
    input: &str,
    parse: impl FnOnce(&str, usize) -> Result<T, json::postgres::Error>,
) -> Result<T, FunctionError> {
    let kb = context.map_or(2048, |ctx| ctx.services.max_stack_depth_kb());
    parse(input, kb.saturating_mul(1024)).map_err(|err| {
        if !matches!(err, json::postgres::Error::Depth) {
            return json_error(input, err);
        }
        let mut report = sql_error::Diagnostic::error(
            sql_error::SqlState::STATEMENT_TOO_COMPLEX, "stack depth limit exceeded",
        );
        report.hint = Some(format!(
            r#"Increase the configuration parameter "max_stack_depth" (currently {kb}kB), after ensuring the platform's stack depth limit is adequate."#
        ));
        FunctionError::Function(Box::new(report))
    })
}

pub(super) fn json_error(input: &str, error: json::postgres::Error) -> FunctionError {
    use json::postgres::{Error, EscapeError};
    use sql_error::{Diagnostic, SqlState};
    let (state, reason) = match error {
        Error::Syntax | Error::Invalid { .. } | Error::Escape { kind: EscapeError::HexDigits | EscapeError::HighSurrogate | EscapeError::LowSurrogate, .. } =>
            (SqlState::INVALID_TEXT_REPRESENTATION, "invalid input syntax for type json"),
        Error::NullCharacter | Error::Escape { kind: EscapeError::Null, .. } =>
            (SqlState::UNTRANSLATABLE_CHARACTER, "unsupported Unicode escape sequence"),
        Error::NumberRange => (SqlState::NUMERIC_VALUE_OUT_OF_RANGE, "value overflows numeric format"),
        Error::Depth => (SqlState::PROGRAM_LIMIT_EXCEEDED, "jsonb nesting limit exceeded"),
    };
    let mut report = Diagnostic::error(state, reason);
    let location = match error {
        Error::Escape { kind, end } => Some((end, match kind {
            EscapeError::HexDigits => r#""\u" must be followed by four hexadecimal digits."#,
            EscapeError::HighSurrogate => "Unicode high surrogate must not follow a high surrogate.",
            EscapeError::LowSurrogate => "Unicode low surrogate must follow a high surrogate.",
            EscapeError::Null => r"\u0000 cannot be converted to text.",
        }.to_owned())),
        Error::Invalid { end, detail } => Some((end, detail)),
        Error::Syntax => json::postgres::syntax_detail(input),
        _ => None,
    };
    if let Some((end, detail)) = location {
        report.detail = Some(detail);
        let prefix = &input[..end];
        let line = prefix.bytes().filter(|&c| c == b'\n').count() + 1;
        let start = prefix.rfind('\n').map_or(0, |i| i + 1);
        // PostgreSQL keeps a 49-byte tail without splitting UTF-8 characters.
        let cut = input.ceil_char_boundary(end.saturating_sub(49));
        let (left, start) = if cut > start + 3 { ("...", cut) } else { ("", start) };
        let right = if end < input.len() && !input[end..].starts_with(['\n', '\r']) { "..." } else { "" };
        report.context = Some(format!("JSON data, line {line}: {left}{}{right}", &input[start..end]));
    }
    FunctionError::Function(Box::new(report))
}

fn input_failure(ty: Oid, value: &str, reason: IntegerError) -> FunctionError {
    use sql_error::{Diagnostic, SqlState};
    let name = ty.display_name();
    let report = match reason {
        IntegerError::Syntax => Diagnostic::error(SqlState::INVALID_TEXT_REPRESENTATION,
            format!(r#"invalid input syntax for type {name}: "{value}""#)),
        IntegerError::Range => Diagnostic::error(SqlState::NUMERIC_VALUE_OUT_OF_RANGE,
            format!(r#"value "{value}" is out of range for type {name}"#)),
    };
    FunctionError::Function(Box::new(report))
}

fn input_error(ty: Oid, value: &str, error: FunctionError) -> FunctionError {
    match error {
        FunctionError::InvalidTemporal | FunctionError::TemporalFieldOverflow =>
            super::clock::datetime_error(ty, value, error),
        FunctionError::SignedOutOfRange { .. } | FunctionError::IntegerDomainOutOfRange
        | FunctionError::FloatOutOfRange => input_failure(ty, value, IntegerError::Range),
        FunctionError::InvalidText | FunctionError::InvalidIntegerLiteral(..)
        | FunctionError::Decimal(DecimalError::InvalidLiteral) => input_failure(ty, value, IntegerError::Syntax),
        other => other,
    }
}

/// Integer input only needs a text view. Avoid creating a text datum and
/// cloning it solely to keep the original spelling available for errors.
pub(super) fn input_integer(value: &str, result: &SqlType) -> Result<ScalarValue, FunctionError> {
    let width = result.integer_width().ok_or(FunctionError::InvalidProgram)?;
    let text = Oid::TEXT.sql_type();
    let view = ScalarValueView::try_bytes(&text, value.as_bytes())?;
    cast_integer(width, view, OverflowPolicy::Error)
        .map_err(|error| input_error(result.oid(), value, error))
}

/// Run a type's text input, including its typmod. Unlike an explicit cast,
/// character input can only discard excess spaces. Preserve operational
/// failures so a caller doing soft validation cannot swallow them.
pub fn input_value(
    context: Option<&FunctionContext<'_>>,
    value: String,
    result: &SqlType,
) -> Result<ScalarValue, FunctionError> {
    let ty = result.oid();
    if matches!(ty, Oid::BIT | Oid::VARBIT) {
        return super::bits::input(&value, result, false);
    }
    if let Some(width) = result.max_chars()
        .filter(|width| value.chars().skip(*width as usize).any(|ch| ch != ' '))
    {
        return Err(FunctionError::Function(Box::new(sql_error::Diagnostic::error(
            sql_error::SqlState::STRING_DATA_RIGHT_TRUNCATION,
            format!("value too long for type {}({width})", ty.display_name()),
        ))));
    }
    let input = text(value);
    convert_representation(context, input.clone(), &Oid::TEXT.sql_type(), Oid::UNKNOWN, result)
        .map_err(|error| {
            let Ok(Some(bytes)) = input.as_bytes() else { return error };
            let Ok(value) = charset::decode_utf8(bytes) else { return error };
            input_error(ty, value, error)
        })
}

use values::text_output::{append_text, OutputError};

impl From<OutputError> for FunctionError {
    fn from(error: OutputError) -> Self {
        match error {
            OutputError::Value(error) => error.into(),
            OutputError::InvalidText => Self::InvalidText,
            OutputError::StringTooLong => Self::StringTooLong,
        }
    }
}

pub fn postgres_text(value: &ScalarValue, source: Oid) -> Result<String, FunctionError> {
    render(None, value.view(&source.sql_type())?, source)
}

fn render(
    context: Option<&FunctionContext<'_>>,
    value: ScalarValueView<'_>,
    source: Oid,
) -> Result<String, FunctionError> {
    // An explicit boolean-to-text cast spells out the value, unlike boolout.
    if let (Oid::BOOL, ScalarValueView::Signed { value, .. }) = (source, value) {
        return Ok((value != 0).to_string());
    }
    if let Some(context) = context {
        if matches!(
            source,
            Oid::REGTYPE
                | Oid::REGROLE
                | Oid::REGNAMESPACE
                | Oid::REGPROCEDURE
                | Oid::REGOPERATOR | Oid::REGOPER | Oid::REGCOLLATION | Oid::REGDATABASE | Oid::REGDICTIONARY
                | Oid::REGCLASS
        ) {
            if let Some(label) = context
                .services
                .session_value(SessionFunction::ObjectName(source), &[value.into_owned()])
            {
                return postgres_text(&label?, Oid::TEXT);
            }
        }
    }
    if let (Some(ctx), Oid::REGPROC, ScalarValueView::Signed { value: n, .. }) = (context, source, value) {
        return Ok(ctx.services.procedure_label(Oid(n as u32))?.into_owned());
    }
    if let (Some(ctx), ScalarValueView::Text { bytes, declaration, .. }) = (context, value) {
        let ty = declaration.base_type();
        if ty.enum_element().is_some() {
            let raw = charset::decode_utf8(bytes).map_err(|_| FunctionError::InvalidText)?;
            return ty.enum_array_text(raw).ok_or(FunctionError::InvalidText);
        }
        if ty.record_fields().is_some() || ty.is_composite() || ty.record_element().is_some() {
            let fields = if let Some(fields) = ty.record_fields() {
                fields.iter().map(|(_, ty)| ty.base_type().oid()).collect::<Vec<_>>()
            } else {
                ctx.services.composite_types(ty.record_element().unwrap_or(ty.oid()))?
                    .iter().map(|ty| ty.base_type().oid()).collect()
            };
            if !fields.is_empty() {
                let text = charset::decode_utf8(bytes).map_err(|_| FunctionError::InvalidText)?;
                return Ok(values::record::output(text, &fields, ty.record_element().is_some(),
                    ctx.services.date_style(), ctx.services.time_zone())?.into_owned());
            }
        }
    }
    let delim = source
        .array_element()
        .or_else(|| match value {
            ScalarValueView::Text { declaration, .. } => declaration.array_storage_element(),
            _ => None,
        })
        .map_or(',', Oid::typdelim);
    let style = match (context, source) {
        (Some(ctx), Oid::DATE | Oid::TIMESTAMP | Oid::TIMESTAMPTZ) => ctx.services.date_style(),
        _ => sql_types::postgres::DateStyle::Iso,
    };
    let zone = context.filter(|_| source == Oid::TIMESTAMPTZ).and_then(|ctx| ctx.services.time_zone());
    let escape = source == Oid::BYTEA && context.is_some_and(|ctx| ctx.services.bytea_escape());
    let result = values::text_output::format(value, source, style, zone, escape)?;
    if delim != ',' {
        let array = Array::parse(&result, Oid::TEXT_ARRAY).ok_or(FunctionError::InvalidText)?;
        let mut out = String::with_capacity(result.len());
        array.write_with(delim, &mut out).map_err(|_| FunctionError::InvalidProgram)?;
        return Ok(out);
    }
    if let Some(ctx) = context.filter(|_| source.is_calendar_array()) {
        return values::array::calendar_text(&result, source, ctx.services.date_style(),
            |s| values::text_output::zone_at(ctx.services.time_zone()?, s)).ok_or(FunctionError::InvalidTemporal);
    }
    if let (Some(ctx), Oid::INTERVAL, ScalarValueView::Text { .. }) = (context, source, value) {
        let span = super::extended::interval::parse(&result)?;
        return Ok(super::extended::interval::format(span, ctx.services.interval_style()));
    }
    Ok(result)
}

/// concat uses type output functions. For example, boolout returns t/f,
/// whereas an explicit cast to text returns true/false.
pub(super) fn append_output(
    context: &FunctionContext<'_>,
    result: &mut String,
    value: ScalarValueView<'_>,
    source: Oid,
) -> Result<(), FunctionError> {
    match value {
        ScalarValueView::Null(_) => {}
        ScalarValueView::Signed { value, .. } if source == Oid::BOOL => {
            result.push_str(sql_types::postgres::boolean_output(value != 0));
        }
        ScalarValueView::Text { declaration, .. } if source.is_calendar_array()
            || source.typdelim() != ','
            || declaration.record_fields().is_some() || declaration.is_composite()
            || declaration.record_element().is_some() || declaration.base_type().enum_element().is_some() => {
            result.push_str(&render(Some(context), value, source)?);
        }
        ScalarValueView::Text {
            bytes, collation, ..
        } => append_text(result, bytes, collation, source)?,
        ScalarValueView::NamedEnum { .. } => result.push_str(value.named_enum_label()?),
        ScalarValueView::Float32 { value, .. } => {
            write!(result, "{}", FloatText(value))
                .map_err(|_| FunctionError::InvalidProgram)?;
        }
        ScalarValueView::Float64 { value, .. } => {
            write!(result, "{}", FloatText(value))
                .map_err(|_| FunctionError::InvalidProgram)?;
        }
        _ => result.push_str(&render(Some(context), value, source)?),
    }
    Ok(())
}

fn boolean(value: ScalarValueView<'_>) -> Result<ScalarValue, FunctionError> {
    let flag = match value {
        ScalarValueView::Signed { value: n, .. } => n != 0,
        ScalarValueView::Text {
            bytes, collation, ..
        } => {
            let text = decode_text(bytes, collation)?;
            sql_types::postgres::parse_boolean(&text)
                .ok_or_else(|| input_failure(Oid::BOOL, &text, IntegerError::Syntax))?
        }
        _ => return Err(FunctionError::TypeMismatch),
    };
    Ok(ScalarValue::boolean(flag))
}

/// Use the same input routines for deparsed constants and executed casts.
pub fn literal_output(ty: Oid, input: &str, interval_style: &str, bytea_escape: bool) -> Option<String> {
    match ty {
        Oid::UUID => Some(sql_types::postgres::parse_uuid(input.as_bytes())?.to_string()),
        Oid::INTERVAL => {
            let value = super::interval_input::read(input, interval_style, -1).ok()?;
            Some(super::extended::interval::format(value, interval_style))
        }
        Oid::BYTEA => {
            let value = super::extended::bytea::input(input).ok()?;
            Some(bytea_output(value.as_bytes().ok()??, bytea_escape))
        }
        _ => None,
    }
}

/// Function-backed pg_cast edges use the prepared argument slots. Typmod
/// procedures may also be invoked directly, with a runtime typmod.
pub(crate) fn convert(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    let target = call.return_type();
    let declaration;
    let result = if call.arguments().len() > 1 {
        declaration = SqlType::from_catalog(target.oid(), call.int4(1)?, target.collation_oid())
            .ok_or(FunctionError::TypeMismatch)?;
        &declaration
    } else {
        target
    };
    if matches!(result.oid(), Oid::BIT | Oid::VARBIT) && call.arguments().len() == 3 {
        return super::bits::coerce(call.value(0)?.as_bytes()?.ok_or(FunctionError::TypeMismatch)?.to_vec(),
            result, call.value(2)?.as_i64()? == Some(1));
    }
    // bpchar and varchar take an isExplicit argument. An implicit
    // coercion may discard only trailing spaces, never other characters.
    if let ([_, _, explicit], Some(limit)) = (call.arguments(), result.max_chars()) {
        if explicit.as_i64()? == Some(0)
            && call
                .text(0)?
                .chars()
                .skip(limit as usize)
                .any(|character| character != ' ')
        {
            return Err(FunctionError::StringTooLong);
        }
    }
    convert_value(
        call.context(),
        call.value(0)?.clone(),
        call.argument_type(0)?,
        result,
    )
}

/// The same representation conversions are needed for explicit I/O coercions
/// and assignments without a pg_proc entry.
pub fn convert_value(
    context: &FunctionContext<'_>,
    value: ScalarValue,
    source_type: &SqlType,
    result: &SqlType,
) -> Result<ScalarValue, FunctionError> {
    if value.is_null() {
        return Ok(ScalarValue::NULL);
    }
    // A checked domain has the same value representation as its base.
    // Array elements have already run their constraints in the constructor.
    if (source_type.is_domain() && source_type.base_type() == result)
        || source_type.domain_array_storage() == Some(result.oid())
        || source_type.enum_element().is_some_and(|ty| ty.is_domain()
            && Some(ty.base_type()) == result.enum_element())
    {
        return Ok(value);
    }
    let source = source_type.base_type().oid();
    let target = result.oid();
    if source != target && source_type.base_type().is_composite() && result.is_composite() {
        return context.services.parent_record(source, target, value);
    }
    if target == Oid::REGCLASS && value.as_bytes().is_ok() {
        return context.services.relation_reference(&value);
    }
    if matches!(target, Oid::REGROLE | Oid::REGNAMESPACE | Oid::REGPROC | Oid::REGDATABASE
        | Oid::REGCOLLATION | Oid::REGDICTIONARY | Oid::REGOPER | Oid::REGOPERATOR) && value.as_bytes().is_ok()
    {
        return context
            .services
            .call(SessionFunction::ObjectId(target), &[value]);
    }
    if target == Oid::TEXT_ARRAY && source_type.enum_element().is_some() {
        return Ok(text(render(Some(context), value.view(source_type)?, source)?));
    }
    if target == Oid::REGTYPE_ARRAY && source == Oid::TEXT_ARRAY {
        let raw = charset::decode_utf8(value.as_bytes()?.ok_or(FunctionError::InvalidText)?)
            .map_err(|_| FunctionError::InvalidText)?;
        let mut array = Array::parse(raw, source).ok_or(FunctionError::InvalidText)?;
        for item in array.elements.iter_mut().flatten() {
            let id = context.services.call(SessionFunction::ObjectId(Oid::REGTYPE), &[text(std::mem::take(item))])?;
            *item = id.as_i64()?.ok_or(FunctionError::InvalidText)?.to_string();
        }
        return Ok(text(array.to_string()));
    }
    if matches!(target, Oid::TEXT | Oid::VARCHAR | Oid::BPCHAR | Oid::TEXT_ARRAY) {
        if source.array_element().is_some_and(Oid::is_reg_type) {
            let raw = render(Some(context), value.view(source_type)?, source)?;
            let mut array = Array::parse(&raw, source).ok_or(FunctionError::InvalidText)?;
            let element = source.array_element().ok_or(FunctionError::InvalidProgram)?;
            for item in array.elements.iter_mut().flatten() {
                let oid = item
                    .parse::<u32>()
                    .map_err(|_| FunctionError::InvalidText)?;
                let id = ScalarValue::bigint(oid.into());
                *item = render(Some(context), id.view(&element.sql_type())?, element)?;
            }
            return convert_representation(
                Some(context),
                text(array.to_string()),
                &Oid::TEXT.sql_type(),
                Oid::TEXT,
                result,
            );
        }
        if source == Oid::REGCLASS {
            let label = context.services.relation_reference(&value)?;
            return convert_representation(
                Some(context),
                label,
                &Oid::TEXT.sql_type(),
                Oid::TEXT,
                result,
            );
        }
    }
    convert_representation(Some(context), value, source_type, source, result)
}

/// Inspect the stored tag before asking for a text view. In particular,
/// rejecting an object or array must not render the entire document.
fn cast_jsonb_scalar(
    context: Option<&FunctionContext<'_>>,
    value: &ScalarValue,
    target: Oid,
    result: &SqlType,
) -> Result<ScalarValue, FunctionError> {
    let invalid = |kind: &str| FunctionError::Function(Box::new(sql_error::Diagnostic::error(
        sql_error::SqlState::INVALID_PARAMETER_VALUE,
        format!("cannot cast jsonb {kind} to type {}", target.display_name()),
    )));
    let json = if let Some(data) = value.packed_json(Oid::JSONB) {
        let node = json::postgres::jsonb::Node::root(data).map_err(|_| values::Error::InvalidRow)?;
        match node.kind() {
            "number" | "boolean" | "null" => node.scalar().map_err(|_| values::Error::InvalidRow)?
                .ok_or(values::Error::InvalidRow)?.as_bytes(),
            kind => return Err(invalid(kind)),
        }
    } else {
        // Computed JSONB results can already hold a scalar spelling.
        value.as_bytes()?.ok_or(FunctionError::TypeMismatch)?
    };
    match json {
        b"null" => return Ok(ScalarValue::NULL),
        b"true" | b"false" if target == Oid::BOOL => return Ok(ScalarValue::boolean(json == b"true")),
        b"true" | b"false" => return Err(invalid("boolean")),
        [b'[', ..] => return Err(invalid("array")),
        [b'{', ..] => return Err(invalid("object")),
        [b'"', ..] => return Err(invalid("string")),
        _ if target == Oid::BOOL => return Err(invalid("numeric")),
        _ => {}
    }
    let raw = charset::decode_utf8(json).map_err(|_| FunctionError::InvalidText)?;
    if let Some(width) = result.integer_width() {
        if let Ok(integer) = raw.parse::<i64>() {
            return exact_to_integer(width, i128::from(integer), OverflowPolicy::Error);
        }
    }
    // Fractional or wider numbers need Numeric's exact rounding and diagnostics.
    let numeric = Oid::NUMERIC.sql_type();
    let number = ScalarValue::decimal_with_type(&numeric, Decimal::postgres_input(raw).map_err(FunctionError::Decimal)?)?;
    convert_representation(context, number, &numeric, Oid::NUMERIC, result)
}

fn convert_representation(
    context: Option<&FunctionContext<'_>>,
    value: ScalarValue,
    source_type: &SqlType,
    source: Oid,
    result: &SqlType,
) -> Result<ScalarValue, FunctionError> {
    let target = result.builtin().ok_or(FunctionError::InvalidProgram)?;
    if source == Oid::JSONB && matches!(target,
        Oid::BOOL | Oid::INT2 | Oid::INT4 | Oid::INT8 | Oid::NUMERIC | Oid::FLOAT4 | Oid::FLOAT8)
    {
        return cast_jsonb_scalar(context, &value, target, result);
    }
    let view = value.output_view(source_type)?;
    let zone = context.and_then(|ctx| ctx.services.time_zone());
    // Preserve dimensions and NULLs. Convert the stored values directly, so a
    // time zone or a non-ISO DateStyle never gets applied in an intermediate cast.
    if source.is_calendar_array() && (target.is_calendar_array() || target == Oid::TIME_ARRAY) {
        let from = source.array_element().ok_or(FunctionError::InvalidProgram)?;
        let to = target.array_element().ok_or(FunctionError::InvalidProgram)?;
        let element = SqlType::from_catalog(to, result.typmod(), to.default_collation())
            .ok_or(FunctionError::InvalidProgram)?;
        let raw = charset::decode_utf8(value.as_bytes()?.ok_or(FunctionError::TypeMismatch)?)
            .map_err(|_| FunctionError::InvalidText)?;
        let mut array = Array::parse(raw, source).ok_or(FunctionError::InvalidText)?;
        let input = from.sql_type();
        for slot in &mut array.elements {
            let Some(item) = slot else { continue };
            let datum = values::array::calendar_value(item, from).ok_or(FunctionError::InvalidTemporal)?;
            let converted = convert_representation(context, ScalarValue::bigint(datum), &input, from, &element)?;
            // A non-null input can yield SQL NULL (e.g. infinite timestamp to time).
            *slot = if converted.is_null() { None } else { Some(postgres_text(&converted, to)?) };
        }
        return Ok(text(array.to_string()));
    }
    match target {
        Oid::TIME | Oid::TIME_WITH_TIME_ZONE if matches!(source, Oid::TIMESTAMP | Oid::TIMESTAMPTZ) => {
            use sql_types::postgres::{time::Time, timestamp};
            let value = value.as_i64()?.ok_or(FunctionError::TypeMismatch)?;
            if Temporal::timestamp_infinity(value).is_some() {
                return Ok(ScalarValue::NULL);
            }
            let offset = zone.filter(|_| source == Oid::TIMESTAMPTZ)
                .map(|tz| tz.offset_at_utc(timestamp::unix_seconds(value)))
                .transpose()?.unwrap_or(0);
            // Apply the offset for this instant, including historical DST.
            let mut time = Time {
                micros: (value.rem_euclid(timestamp::DAY) + i64::from(offset) * 1_000_000)
                    .rem_euclid(timestamp::DAY),
                east: (target == Oid::TIME_WITH_TIME_ZONE).then_some(offset),
            };
            time.round_to(result.typmod());
            Ok(text(time.to_string()))
        }
        Oid::TIME if source == Oid::INTERVAL => {
            let raw = charset::decode_utf8(view.as_bytes()?.ok_or(FunctionError::TypeMismatch)?)
                .map_err(|_| FunctionError::InvalidText)?;
            let mut clock = super::clock::from_interval(raw)?;
            clock.round_to(result.typmod());
            Ok(text(clock.to_string()))
        }
        Oid::TIME | Oid::TIME_WITH_TIME_ZONE => {
            use sql_types::postgres::time::TimeError;
            let input = render(context, view, source)?;
            let east = if target == Oid::TIME_WITH_TIME_ZONE {
                Some(context.map(|ctx| ctx.services.current_time_offset()).transpose()?.unwrap_or(0))
            } else { None };
            let relative = context.map(|ctx| super::clock::relative_time(input.trim(), target, ctx.services))
                .transpose()?.flatten();
            let mut clock = if let Some(micros) = relative {
                sql_types::postgres::time::Time { micros, east }
            } else {
                super::clock::parse(&input, east, context.map(|ctx| ctx.services)).map_err(|why| {
                    use sql_error::SqlState;
                    let (state, message) = match why {
                        TimeError::Displacement => (SqlState::INVALID_TIME_ZONE_DISPLACEMENT_VALUE,
                            format!(r#"time zone displacement out of range: "{input}""#)),
                        TimeError::UnknownZone(name) => (SqlState::INVALID_PARAMETER_VALUE,
                            format!(r#"time zone "{name}" not recognized"#)),
                        TimeError::Syntax => (SqlState::INVALID_DATETIME_FORMAT,
                            format!(r#"invalid input syntax for type {}: "{input}""#,
                                if target == Oid::TIME { "time" } else { target.display_name() })),
                        TimeError::Range => (SqlState::DATETIME_FIELD_OVERFLOW,
                            format!(r#"date/time field value out of range: "{input}""#)),
                    };
                    FunctionError::Function(Box::new(sql_error::Diagnostic::error(state, message)))
                })?
            };
            clock.round_to(result.typmod());
            Ok(text(clock.to_string()))
        }
        Oid::BIT if matches!(source, Oid::INT4 | Oid::INT8) => {
            let n = value.as_i64()?.ok_or(FunctionError::TypeMismatch)?;
            let width = result.typmod().max(1) as usize;
            let bits: Vec<_> = (0..width).rev()
                .map(|i| b'0' + ((n >> i.min(63)) & 1) as u8)
                .collect();
            Ok(ScalarValue::binary(bits.into()))
        }
        Oid::BIT | Oid::VARBIT => {
            let raw = render(context, view, source)?;
            super::bits::input(&raw, result, source != Oid::UNKNOWN)
        }
        Oid::MACADDR | Oid::MACADDR8 => {
            use sql_error::{Diagnostic, SqlState};
            use sql_types::postgres::mac::{self, MacError};
            let extended = target == Oid::MACADDR8;
            let bytes = if matches!(source, Oid::MACADDR | Oid::MACADDR8) {
                mac::resize(view.as_bytes()?.ok_or(FunctionError::TypeMismatch)?, extended)
            } else {
                let raw = render(context, view, source)?;
                match mac::parse(&raw, extended) {
                    Err(MacError::Octet) => return Err(FunctionError::Function(Box::new(
                        Diagnostic::error(SqlState::NUMERIC_VALUE_OUT_OF_RANGE,
                            format!(r#"invalid octet value in "macaddr" value: "{raw}""#)),
                    ))),
                    other => other,
                }
            };
            match bytes {
                Ok(bytes) => Ok(ScalarValue::binary(bytes.into())),
                Err(MacError::CannotShorten) => {
                    let mut report = Diagnostic::error(SqlState::NUMERIC_VALUE_OUT_OF_RANGE,
                        "macaddr8 data out of range to convert to macaddr");
                    report.hint = Some("Only addresses that have FF and FE as values in the 4th and 5th bytes from the left, for example xx:xx:xx:ff:fe:xx:xx:xx, are eligible to be converted from macaddr8 to macaddr.".into());
                    Err(FunctionError::Function(Box::new(report)))
                }
                Err(_) => Err(FunctionError::InvalidText),
            }
        }
        Oid::UUID if source == Oid::UUID => Ok(value),
        Oid::UUID if source == Oid::BYTEA => {
            let bytes = view.as_bytes()?.ok_or(FunctionError::TypeMismatch)?;
            if bytes.len() != 16 {
                let mut error = sql_error::Diagnostic::error(
                    sql_error::SqlState::INVALID_BINARY_REPRESENTATION,
                    "invalid input length for type uuid",
                );
                error.detail = Some(format!("Expected 16 bytes, got {}.", bytes.len()));
                return Err(FunctionError::Function(Box::new(error)));
            }
            Ok(ScalarValue::from_bytes(result, bytes)?)
        }
        Oid::UUID => {
            let id = sql_types::postgres::parse_uuid(
                view.as_bytes()?.ok_or(FunctionError::InvalidText)?,
            )
            .ok_or(FunctionError::InvalidText)?;
            Ok(ScalarValue::from_bytes(result, id.as_bytes())?)
        }
        Oid::INT4_RANGE => {
            let range = sql_types::postgres::Int4Range::try_parse(&render(context, view, source)?)
                .map_err(int4_range_error)?;
            Ok(text(range.to_string()))
        }
        Oid::INET | Oid::CIDR => {
            let network = sql_types::postgres::Network::parse(
                &render(context, view, source)?,
                target == Oid::CIDR,
            )
            .ok_or(FunctionError::InvalidText)?;
            Ok(text(network.to_string()))
        }
        Oid::LINE => {
            let line = sql_types::postgres::Line::parse(&render(context, view, source)?)
                .map_err(geometry_input_error)?;
            Ok(text(line.to_string()))
        }
        Oid::LSEG | Oid::BOX | Oid::PATH | Oid::POLYGON => {
            let geometry =
                sql_types::postgres::Geometry::parse(&render(context, view, source)?, target)
                    .map_err(geometry_input_error)?;
            Ok(text(geometry.to_string()))
        }
        Oid::INTERVAL if source == Oid::INTERVAL => {
            let input = charset::decode_utf8(view.as_bytes()?.ok_or(FunctionError::TypeMismatch)?)
                .map_err(|_| FunctionError::InvalidText)?;
            let span = super::extended::interval::parse(input)?;
            let span = super::interval_input::adjust(span, result.typmod())?;
            Ok(super::extended::interval::value_of(span))
        }
        Oid::INTERVAL if source == Oid::TIME => {
            let clock = sql_types::postgres::time::Time::from_storage(&render(context, view, source)?, false)
                .map_err(|_| FunctionError::InvalidTemporal)?;
            Ok(super::extended::interval::value_of(pg_interval::Interval::new(0, 0, clock.micros)))
        }
        Oid::INTERVAL => {
            let input = render(context, view, source)?;
            let style = context.map_or("postgres", |ctx| ctx.services.interval_style());
            let interval = super::interval_input::read(&input, style, result.typmod())?;
            Ok(text(super::extended::interval::render(interval)))
        }
        Oid::PG_NDISTINCT | Oid::PG_DEPENDENCIES if source == target => Ok(value),
        Oid::PG_NDISTINCT | Oid::PG_DEPENDENCIES => {
            let raw = render(context, view, source)?;
            super::statistics::input(&raw, target).map(text)
        }
        Oid::PG_SNAPSHOT | Oid::TXID_SNAPSHOT => {
            let input = render(context, view, source)?;
            let snapshot = sql_types::postgres::PgSnapshot::parse(&input)
                .ok_or_else(|| input_failure(Oid::PG_SNAPSHOT, &input, IntegerError::Syntax))?;
            Ok(text(snapshot.to_string()))
        }
        Oid::CIRCLE => {
            let circle = sql_types::postgres::Circle::parse(&render(context, view, source)?)
                .map_err(geometry_input_error)?;
            Ok(text(circle.to_string()))
        }
        Oid::POINT => {
            let point = sql_types::postgres::Point::parse(&render(context, view, source)?)
                .map_err(geometry_input_error)?;
            Ok(text(point.to_string()))
        }
        Oid::MONEY => {
            if let ScalarValueView::Signed { value: n, .. } = view {
                return if source == Oid::MONEY {
                    Ok(value)
                } else {
                    n.checked_mul(100)
                        .map(ScalarValue::bigint)
                        .ok_or_else(|| range_error("bigint"))
                };
            }
            if let ScalarValueView::Decimal { value, .. } = view {
                if !value.is_finite() {
                    return Err(nonfinite_conversion(value, "bigint"));
                }
                let target = SqlType::decimal(19, 2).map_err(|_| FunctionError::InvalidProgram)?;
                let cents = value.cast(&target).ok().and_then(|n| n.truncated_coefficient_i64(2))
                    .ok_or_else(|| range_error("bigint"))?;
                return Ok(ScalarValue::bigint(cents));
            }
            let input = render(context, view, source)?;
            sql_types::postgres::Money::parse(&input)
                .map(|n| ScalarValue::bigint(n.0))
                .map_err(|reason| input_failure(Oid::MONEY, &input, reason))
        }
        Oid::PG_LSN => {
            let lsn = sql_types::postgres::Lsn::parse(&render(context, view, source)?)
                .ok_or(FunctionError::InvalidText)?;
            Ok(ScalarValue::bigint(lsn.packed()))
        }
        Oid::TID => {
            let id = sql_types::postgres::TupleId::parse(&render(context, view, source)?)
                .ok_or(FunctionError::InvalidText)?;
            Ok(ScalarValue::bigint(id.packed()))
        }
        Oid::XID if source == Oid::XID8 => match view {
            ScalarValueView::Signed { value: n, .. } => {
                Ok(ScalarValue::bigint(i64::from(n as u32)))
            }
            _ => Err(FunctionError::TypeMismatch),
        },
        Oid::OID_ARRAY | Oid::INT4_ARRAY
            if matches!((source, target), (Oid::INT4_ARRAY, Oid::OID_ARRAY) | (Oid::OID_ARRAY, Oid::INT4_ARRAY)) =>
        {
            // Like the binary-compatible scalar cast, preserve all 32 bits.
            // Array storage uses each element's external spelling.
            let input = charset::decode_utf8(view.as_bytes()?.ok_or(FunctionError::TypeMismatch)?)
                .map_err(|_| FunctionError::InvalidText)?;
            let mut array = Array::parse(input, source).ok_or(FunctionError::InvalidText)?;
            for item in array.elements.iter_mut().flatten() {
                *item = if target == Oid::OID_ARRAY {
                    item.parse::<i32>().map_err(|_| FunctionError::InvalidText)?.cast_unsigned().to_string()
                } else {
                    item.parse::<u32>().map_err(|_| FunctionError::InvalidText)?.cast_signed().to_string()
                };
            }
            Ok(text(array.to_string()))
        }
        Oid::INT2_ARRAY | Oid::INT4_ARRAY | Oid::INT8_ARRAY
            if matches!(
                source,
                Oid::TEXT_ARRAY | Oid::INT2_ARRAY | Oid::INT4_ARRAY | Oid::INT8_ARRAY
            ) =>
        {
            let width = target
                .array_element()
                .and_then(|ty| ty.sql_type().integer_width())
                .ok_or(FunctionError::TypeMismatch)?;
            let input = charset::decode_utf8(view.as_bytes()?.ok_or(FunctionError::TypeMismatch)?)
                .map_err(|_| FunctionError::InvalidText)?;
            let mut array = Array::parse(input, source).ok_or(FunctionError::InvalidText)?;
            let ty = Oid::TEXT.sql_type();
            for item in array.elements.iter_mut().flatten() {
                let value = ScalarValueView::try_bytes(&ty, item.as_bytes())?;
                let integer = cast_integer(width, value, OverflowPolicy::Error)?;
                *item = integer
                    .as_i64()?
                    .ok_or(FunctionError::TypeMismatch)?
                    .to_string();
            }
            Ok(text(array.to_string()))
        }
        Oid::INT2_VECTOR | Oid::OID_VECTOR => {
            let input = render(context, view, source)?;
            let element = target.array_element().ok_or(FunctionError::InvalidProgram)?;
            integer::vector(&input, element).map(text)
                .map_err(|(why, suffix)| input_failure(element, suffix, why))
        }
        oid if oid.is_true_array() && oid.supports_value() && !oid.pseudo() => {
            let input = render(context, view, source)?;
            let ty = if matches!((source, target), (Oid::INT2_VECTOR, Oid::INT2_ARRAY)
                | (Oid::OID_VECTOR, Oid::REGTYPE_ARRAY)) {
                source
            } else {
                target
            };
            let element = ty.array_element().ok_or(FunctionError::InvalidProgram)?;
            let delim = source.array_element().unwrap_or(element).typdelim();
            let mut array = if (matches!(element,
                Oid::BIT | Oid::VARBIT | Oid::INT4_RANGE | Oid::TIME_WITH_TIME_ZONE
                | Oid::BYTEA | Oid::JSON | Oid::JSONPATH | Oid::JSONB | Oid::INTERVAL
                | Oid::TIMESTAMPTZ | Oid::TIMESTAMP | Oid::DATE | Oid::TIME | Oid::XID
                | Oid::INT2 | Oid::INT4 | Oid::INT8 | Oid::BOX
            ) || delim != ',') && ty.is_true_array() {
                let element_type = SqlType::from_catalog(element, result.typmod(), element.default_collation())
                    .ok_or(FunctionError::InvalidProgram)?;
                let mut items = Vec::new();
                use sql_types::postgres::VisitError;
                let dimensions = Array::visit_with(&input, delim, |item| {
                    let value = item.map(|raw| {
                        let value = if matches!(element, Oid::BIT | Oid::VARBIT) {
                            super::bits::input(raw, &element_type, source != Oid::UNKNOWN)?
                        } else {
                            input_value(context, raw.to_owned(), &element_type)?
                        };
                        postgres_text(&value, element)
                    }).transpose()?;
                    items.push(value);
                    Ok(())
                }).map_err(|e| match e {
                    VisitError::Syntax(error) => array_input_error(&input, error),
                    VisitError::Item { source, .. } => source,
                })?;
                Array { dimensions, elements: items }
            } else {
                Array::try_parse(&input, ty).map_err(|e| array_input_error(&input, e))?
            };
            if matches!(target, Oid::BPCHAR_ARRAY | Oid::VARCHAR_ARRAY | Oid::TEXT_ARRAY) {
                for item in array.elements.iter_mut().flatten() {
                    // The boolean-to-text cast spells out true/false. Array
                    // serialization instead uses boolout's one-letter form.
                    if source == Oid::BOOL_ARRAY {
                        let element = input_value(context, std::mem::take(item), &Oid::BOOL.sql_type())?;
                        *item = postgres_text(&element, Oid::BOOL)?;
                    }
                    if source == Oid::BPCHAR_ARRAY && target != Oid::BPCHAR_ARRAY {
                        item.truncate(item.trim_end_matches(' ').len());
                    }
                    if result.typmod() > 4 {
                        let width = (result.typmod() - 4) as usize;
                        if let Some((offset, _)) = item.char_indices().nth(width) {
                            if source == Oid::UNKNOWN && !item[offset..].trim_matches(' ').is_empty() {
                                let element = target.array_element().ok_or(FunctionError::InvalidProgram)?;
                                return Err(FunctionError::Function(Box::new(sql_error::Diagnostic::error(
                                    sql_error::SqlState::STRING_DATA_RIGHT_TRUNCATION,
                                    format!("value too long for type {}({width})", element.display_name()),
                                ))));
                            }
                            item.truncate(offset);
                        }
                        if target == Oid::BPCHAR_ARRAY {
                            item.extend(std::iter::repeat_n(' ', width - item.chars().count()));
                        }
                    }
                }
            }
            if target == Oid::ACLITEM_ARRAY {
                for item in array.elements.iter_mut().flatten() {
                    *item = item.parse::<sql_types::postgres::acl::AclItem>()
                        .map_err(FunctionError::InvalidAclItem)?.to_string();
                }
            }
            if target == Oid::NUMERIC_ARRAY {
                for item in array.elements.iter_mut().flatten() {
                    let number = postgres_input(std::mem::take(item), Oid::NUMERIC, result.typmod())?;
                    *item = postgres_text(&number, Oid::NUMERIC)?;
                }
            }
            Ok(text(array.to_string()))
        }
        Oid::ACLITEM => render(context, view, source)?
            .parse::<sql_types::postgres::acl::AclItem>()
            .map(|item| text(item.to_string()))
            .map_err(FunctionError::InvalidAclItem),
        Oid::REGCONFIG if value.as_bytes().is_ok() => {
            let raw = render(context, view, source)?;
            let oid = sql_types::postgres::SearchConfig::parse_oid(&raw).ok_or_else(||
                FunctionError::Function(Box::new(sql_error::Diagnostic::error(
                    sql_error::SqlState::UNDEFINED_OBJECT,
                    format!(r#"text search configuration "{raw}" does not exist"#),
                )))
            )?;
            Ok(ScalarValue::bigint(oid.into()))
        }
        Oid::JSONPATH if source == Oid::JSONPATH => Ok(value),
        Oid::JSONPATH => super::jsonpath::input(&render(context, view, source)?),
        Oid::TSQUERY if source == Oid::TSQUERY => Ok(value),
        Oid::TSQUERY => super::search::query_input(&render(context, view, source)?).map(text),
        Oid::TSVECTOR if source == Oid::TSVECTOR => Ok(value),
        Oid::TSVECTOR => {
            use sql_types::postgres::{TsVector, VectorError};
            use sql_error::{Diagnostic, SqlState};
            let raw = render(context, view, source)?;
            let vector = TsVector::parse(&raw).map_err(|error| {
                let (code, message) = match error {
                    VectorError::Syntax => (SqlState::SYNTAX_ERROR, format!(r#"syntax error in tsvector: "{raw}""#)),
                    VectorError::Position => (SqlState::SYNTAX_ERROR, format!(r#"wrong position info in tsvector: "{raw}""#)),
                    VectorError::LongWord(n) => (SqlState::PROGRAM_LIMIT_EXCEEDED,
                        format!("word is too long ({n} bytes, max 2047 bytes)")),
                    VectorError::TooLarge(n) => (SqlState::PROGRAM_LIMIT_EXCEEDED,
                        format!("string is too long for tsvector ({n} bytes, max 1048575 bytes)")),
                };
                FunctionError::Function(Box::new(Diagnostic::error(code, message)))
            })?;
            Ok(text(vector.to_string()))
        }
        Oid::JSONB if source == Oid::JSONB => Ok(value),
        Oid::JSONB => {
            let raw = render(context, view, source)?;
            let data = json_input(context, &raw, json::postgres::jsonb::encode_with_budget)?;
            Ok(ScalarValue::from_json_storage(Oid::JSONB, data)?)
        }
        Oid::XML => {
            let input = render(context, view, source)?;
            super::xml::check_content(&input)?;
            Ok(text(input))
        }
        Oid::JSON => {
            let raw = render(context, view, source)?;
            json_input(context, &raw, json::postgres::validate_with_budget)?;
            // PostgreSQL json retains the original whitespace and duplicate keys.
            Ok(text(raw))
        }
        Oid::DATE | Oid::TIMESTAMP | Oid::TIMESTAMPTZ => {
            if target == source && result.typmod() == source_type.typmod() {
                return Ok(value);
            }
            if matches!(source, Oid::DATE | Oid::TIMESTAMP | Oid::TIMESTAMPTZ) {
                return super::clock::convert_calendar(
                    value.as_i64()?.ok_or(FunctionError::InvalidTemporal)?, source, result, zone,
                ).map(ScalarValue::bigint);
            }
            let literal = render(context, view, source)?;
            if target != Oid::DATE {
                return super::timestamp_input::read(&literal, result, context.map(|ctx| ctx.services))
                    .map(ScalarValue::bigint);
            }
            let literal = temporal_fields(&literal);
            if let Some(ctx) = context {
                if let Some(n) = super::clock::relative_time(literal, target, ctx.services)? {
                    return Ok(ScalarValue::bigint(n));
                }
            }
            let order = context.map_or(sql_types::postgres::DateOrder::Mdy, |ctx| ctx.services.date_order());
            super::clock::date_input(literal, order).map(ScalarValue::bigint)
        }
        Oid::BOOL => boolean(view),
        Oid::XID8 | Oid::OID8 => {
            let id = match view {
                ScalarValueView::Signed { value, .. } if source == target => return Ok(ScalarValue::bigint(value)),
                ScalarValueView::Signed { value, .. } => value as u64,
                _ => {
                    let input = render(context, view, source)?;
                    integer::unsigned(&input).map_err(|why| input_failure(target, &input, why))?
                }
            };
            Ok(ScalarValue::bigint(integer::pack_unsigned(id)))
        }
        Oid::INT8 if source == Oid::OID8 => match view {
            ScalarValueView::Signed { value, .. } => Ok(ScalarValue::bigint(integer::unpack_unsigned(value) as i64)),
            _ => Err(FunctionError::TypeMismatch),
        },
        Oid::INT2 | Oid::INT4 | Oid::INT8 => {
            let integer = result
                .integer_width()
                .ok_or(FunctionError::InvalidProgram)?;
            let bigint = Oid::INT8.sql_type();
            let v = match view {
                ScalarValueView::Binary { bytes, .. } if source == Oid::BIT => {
                    if bytes.len() > integer.bits() as usize {
                        return Err(range_error(target.display_name()));
                    }
                    let n = bytes.iter().fold(0i64, |n, b| (n << 1) | i64::from(b & 1));
                    let n = if target == Oid::INT4 { i64::from(n as i32) } else { n };
                    return Ok(ScalarValue::signed_integer(integer, n)?);
                }
                ScalarValueView::Binary { bytes, .. } => {
                    if bytes.len() > target.len_bytes() as usize {
                        return Err(range_error(target.display_name()));
                    }
                    let mut data = [0; 8];
                    data[8 - bytes.len()..].copy_from_slice(bytes);
                    let signed = match target {
                        Oid::INT2 => i64::from(i64::from_be_bytes(data) as i16),
                        Oid::INT4 => i64::from(i64::from_be_bytes(data) as i32),
                        _ => i64::from_be_bytes(data),
                    };
                    ScalarValueView::signed_with_type(&bigint, signed)?
                }
                ScalarValueView::Signed { value: n, .. }
                    if matches!(
                        source,
                        Oid::OID
                            | Oid::REGPROC
                            | Oid::REGPROCEDURE
                            | Oid::REGOPERATOR | Oid::REGOPER | Oid::REGCOLLATION | Oid::REGDATABASE | Oid::REGDICTIONARY
                            | Oid::REGTYPE
                            | Oid::REGCLASS
                            | Oid::REGROLE
                            | Oid::REGNAMESPACE | Oid::REGCONFIG
                            | Oid::XID
                            | Oid::CID
                    ) && target == Oid::INT4 =>
                {
                    ScalarValueView::signed_with_type(&bigint, n as i32 as i64)?
                }
                ScalarValueView::Text { bytes, .. } if source == Oid::CHAR => {
                    let [byte] = bytes else {
                        return Err(FunctionError::TypeMismatch);
                    };
                    let signed = i64::from(*byte as i8);
                    ScalarValueView::signed_with_type(&bigint, signed)?
                }
                ScalarValueView::Float32 { .. } | ScalarValueView::Float64 { .. } => {
                    let rounded = view.to_double()?.round_ties_even();
                    let (min, max) = integer.bounds();
                    // Test the exclusive upper bound before converting to i64.
                    // INT64_MAX rounds up to 2^63 when represented as a double.
                    if !(min as f64..(max + 1) as f64).contains(&rounded) {
                        return Err(range_error(target.display_name()));
                    }
                    return Ok(ScalarValue::signed_integer(integer, rounded as i64)?);
                }
                _ => view,
            };
            cast_integer(integer, v, OverflowPolicy::Error)
        }
        Oid::OID
        | Oid::REGPROC
        | Oid::REGPROCEDURE
        | Oid::REGOPERATOR | Oid::REGOPER | Oid::REGCOLLATION | Oid::REGDATABASE | Oid::REGDICTIONARY
        | Oid::REGTYPE
        | Oid::REGCLASS
        | Oid::REGROLE
        | Oid::REGNAMESPACE | Oid::REGCONFIG
        | Oid::XID
        | Oid::CID => {
            if let ScalarValueView::Signed { value: n, .. } = view {
                if target == Oid::OID && source == Oid::INT8 && u32::try_from(n).is_err() {
                    return Err(range_error("OID"));
                }
                if !(i64::from(i32::MIN)..=i64::from(u32::MAX)).contains(&n) {
                    return Err(FunctionError::IntegerDomainOutOfRange);
                }
                return Ok(ScalarValue::bigint(i64::from(n as u32)));
            }
            if matches!(target, Oid::OID | Oid::XID) {
                let input = render(context, view, source)?;
                let id = integer::oid(&input).map_err(|why| input_failure(target, &input, why))?;
                return Ok(ScalarValue::bigint(i64::from(id)));
            }
            if target == Oid::REGTYPE {
                let name = render(context, view, source)?;
                if let Some(ty) = Oid::BUILTINS
                    .iter()
                    .find(|ty| ty.name() == name || ty.display_name() == name)
                {
                    return Ok(ScalarValue::bigint((*ty).into()));
                }
            }
            let n = render(context, view, source)?
                .trim()
                .parse::<i64>()
                .map_err(|_| FunctionError::InvalidText)?;
            if !(i64::from(i32::MIN)..=i64::from(u32::MAX)).contains(&n) {
                return Err(FunctionError::IntegerDomainOutOfRange);
            }
            Ok(ScalarValue::bigint(i64::from(n as u32)))
        }
        Oid::CHAR => {
            let byte = match view {
                ScalarValueView::Signed { value, .. } => {
                    i8::try_from(value).map_err(|_| FunctionError::IntegerDomainOutOfRange)? as u8
                }
                ScalarValueView::Text { bytes, .. } => sql_types::postgres::parse_char(bytes),
                _ => return Err(FunctionError::TypeMismatch),
            };
            Ok(ScalarValue::from_bytes(result, &[byte])?)
        }
        Oid::TEXT | Oid::NAME | Oid::VARCHAR | Oid::BPCHAR | Oid::REFCURSOR => {
            let mut s = render(context, view, source)?;
            if source == Oid::BPCHAR && target != Oid::BPCHAR {
                s.truncate(s.trim_end_matches(' ').len());
            }
            if target == Oid::NAME {
                s.truncate(s.floor_char_boundary(63));
            } else if let Some(width) = result.max_chars() {
                let width = width as usize;
                if let Some((i, _)) = s.char_indices().nth(width) {
                    s.truncate(i);
                }
                if target == Oid::BPCHAR {
                    s.extend(std::iter::repeat_n(' ', width - s.chars().count()));
                }
            }
            encode_text(result, &s)
        }
        Oid::BYTEA => match view {
            ScalarValueView::Float32 { value, .. } => Ok(ScalarValue::binary(value.to_be_bytes().into())),
            ScalarValueView::Float64 { value, .. } => Ok(ScalarValue::binary(value.to_be_bytes().into())),
            ScalarValueView::Signed { value: n, .. }
                if matches!(source, Oid::INT2 | Oid::INT4 | Oid::INT8) =>
            {
                Ok(ScalarValue::binary(
                    n.to_be_bytes()[8 - source.len_bytes() as usize..].into(),
                ))
            }
            ScalarValueView::Text {
                bytes, collation, ..
            } if bytes.contains(&b'\\') => {
                super::extended::bytea::input(&decode_text(bytes, collation)?)
            }
            ScalarValueView::Binary { .. } | ScalarValueView::Text { .. } => {
                Ok(ScalarValue::binary(value.into_bytes()?))
            }
            _ => Err(FunctionError::TypeMismatch),
        },
        Oid::NUMERIC => {
            // Same-OID casts may still round and check precision. A dynamic
            // result retains the input's scale, including trailing zeroes.
            if let Some(spec) = result.numeric_spec() {
                if let ScalarValueView::Decimal { value, .. } = view {
                    if !value.is_finite() && !value.is_nan() {
                        let mut diagnostic = sql_error::Diagnostic::error(
                            sql_error::SqlState::NUMERIC_VALUE_OUT_OF_RANGE, "numeric field overflow",
                        );
                        diagnostic.detail = Some(format!(
                            "A field with precision {}, scale {} cannot hold an infinite value.",
                            spec.precision, spec.scale
                        ));
                        return Err(FunctionError::Function(Box::new(diagnostic)));
                    }
                }
            }
            let number = match view {
                ScalarValueView::Signed { value, .. } if source == Oid::MONEY => {
                    Decimal::from_signed_bytes(&value.to_be_bytes(), 2).and_then(|n| n.cast(result))
                }
                ScalarValueView::Signed { .. } | ScalarValueView::Decimal { .. } => {
                    decimal_operand(view)?.cast(result)
                }
                _ => {
                    Decimal::postgres_input(render(context, view, source)?.trim_ascii()).and_then(|n| n.cast(result))
                }
            }
            .map_err(|e| match e {
                DecimalError::InvalidLiteral => FunctionError::InvalidText,
                DecimalError::OutOfRange => numeric_overflow(result),
                _ => FunctionError::Decimal(e),
            })?;
            Ok(ScalarValue::decimal_with_type(result, number)?)
        }
        Oid::FLOAT4 | Oid::FLOAT8 => match view {
            ScalarValueView::Float32 { value: n, .. } if target == Oid::FLOAT8 =>
                Ok(ScalarValue::double(f64::from(n))),
            ScalarValueView::Float64 { value: n, .. } if target == Oid::FLOAT4 =>
                super::float::narrow(n),
            ScalarValueView::Float32 { .. } | ScalarValueView::Float64 { .. } => Ok(value),
            _ => super::float::input(&render(context, view, source)?, target),
        },
        _ => Err(FunctionError::TypeMismatch),
    }
}
