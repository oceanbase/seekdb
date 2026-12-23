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
    postgres::{integer::{self, IntegerError}, routines::SessionFunction, Array},
    IntegerWidth, Oid, SqlType,
};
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

fn append_text(
    result: &mut String,
    bytes: &[u8],
    collation: TextCollation,
    source: Oid,
) -> Result<(), FunctionError> {
    if source == Oid::CHAR {
        let [byte] = bytes else {
            return Err(FunctionError::TypeMismatch);
        };
        values::write_postgres_char(result, *byte).map_err(|_| FunctionError::InvalidProgram)?;
    } else {
        result.push_str(&decode_text(bytes, collation)?);
    }
    Ok(())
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

fn array_input_error(raw: &str, error: sql_types::postgres::ArrayInputError) -> FunctionError {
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

fn check_json_stack(context: Option<&FunctionContext<'_>>, input: &str) -> Result<(), FunctionError> {
    let kb = context.map_or(2048, |ctx| ctx.services.max_stack_depth_kb());
    if json::postgres::exceeds_stack_budget(input, kb.saturating_mul(1024)) {
        let mut report = sql_error::Diagnostic::error(
            sql_error::SqlState::STATEMENT_TOO_COMPLEX, "stack depth limit exceeded",
        );
        report.hint = Some(format!(
            r#"Increase the configuration parameter "max_stack_depth" (currently {kb}kB), after ensuring the platform's stack depth limit is adequate."#
        ));
        return Err(FunctionError::Function(Box::new(report)));
    }
    Ok(())
}

fn jsonpath_input(input: &str) -> Result<ScalarValue, FunctionError> {
    use json::postgres::jsonpath::{normalize_checked, InputError};
    use sql_error::{Diagnostic, SqlState};
    let mut invalid_pattern = None;
    let result = normalize_checked(input, |source, flags| {
        if invalid_pattern.is_none() && !flags.contains('q') {
            invalid_pattern = super::regexp::Pattern::compile(source, flags).err();
        }
    });
    if let Some(error) = invalid_pattern {
        return Err(FunctionError::Function(Box::new(error)));
    }
    let err = match result {
        Ok(normalized) => return Ok(text(normalized)),
        Err(err) => err,
    };
    let mut report = match err {
        InputError::Invalid => return Err(FunctionError::InvalidText),
        InputError::Syntax(ref message) => Diagnostic::error(SqlState::SYNTAX_ERROR, message.clone()),
        InputError::Null => Diagnostic::error(SqlState::UNTRANSLATABLE_CHARACTER, "unsupported Unicode escape sequence"),
        InputError::LowSurrogate | InputError::HighSurrogate => Diagnostic::error(
            SqlState::INVALID_TEXT_REPRESENTATION, "invalid input syntax for type jsonpath"),
        InputError::RegexFlag(_) => Diagnostic::error(SqlState::SYNTAX_ERROR, "invalid input syntax for type jsonpath"),
        InputError::ExpandedRegex => Diagnostic::error(SqlState::FEATURE_NOT_SUPPORTED,
            r#"XQuery "x" flag (expanded regular expressions) is not implemented"#),
        InputError::Range => Diagnostic::error(SqlState::NUMERIC_VALUE_OUT_OF_RANGE, "value overflows numeric format"),
        InputError::Depth => Diagnostic::error(SqlState::PROGRAM_LIMIT_EXCEEDED, "jsonpath nesting limit exceeded"),
    };
    report.detail = match err {
        InputError::Null => Some(r"\u0000 cannot be converted to text.".into()),
        InputError::HighSurrogate => Some("Unicode high surrogate must not follow a high surrogate.".into()),
        InputError::LowSurrogate => Some("Unicode low surrogate must follow a high surrogate.".into()),
        InputError::RegexFlag(c) => Some(format!(r#"Unrecognized flag character "{c}" in LIKE_REGEX predicate."#)),
        _ => None,
    };
    Err(FunctionError::Function(Box::new(report)))
}

pub(super) fn json_error(input: &str, error: json::postgres::Error) -> FunctionError {
    use json::postgres::{Error, EscapeError};
    use sql_error::{Diagnostic, SqlState};
    let (state, reason) = match error {
        Error::Syntax | Error::Escape { kind: EscapeError::HexDigits | EscapeError::HighSurrogate | EscapeError::LowSurrogate, .. } =>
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
            let Ok(value) = std::str::from_utf8(bytes) else { return error };
            match error {
                FunctionError::InvalidTemporal | FunctionError::TemporalFieldOverflow =>
                    super::clock::datetime_error(ty, value, error),
                FunctionError::SignedOutOfRange { .. } | FunctionError::IntegerDomainOutOfRange
                | FunctionError::FloatOutOfRange => input_failure(ty, value, IntegerError::Range),
                FunctionError::InvalidText | FunctionError::InvalidIntegerLiteral(..)
                | FunctionError::Decimal(DecimalError::InvalidLiteral) => input_failure(ty, value, IntegerError::Syntax),
                other => other,
            }
        })
}

/// In escape output every nonprintable byte is octal. This differs from
/// encode(..., 'escape'), which preserves ASCII control bytes except NUL.
pub fn bytea_output(bytes: &[u8], escape: bool) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    if escape {
        for &byte in bytes {
            match byte {
                b'\\' => out.push_str(r"\\"),
                32..=126 => out.push(char::from(byte)),
                _ => write!(out, "\\{byte:03o}").unwrap(),
            }
        }
    } else {
        out.reserve(2 + 2 * bytes.len());
        out.push_str(r"\x");
        for byte in bytes { write!(out, "{byte:02x}").unwrap(); }
    }
    out
}

pub fn postgres_text(value: &ScalarValue, source: Oid) -> Result<String, FunctionError> {
    render(None, value.view(&source.sql_type())?, source)
}

pub(super) fn render(
    context: Option<&FunctionContext<'_>>,
    value: ScalarValueView<'_>,
    source: Oid,
) -> Result<String, FunctionError> {
    if let Some(context) = context {
        if matches!(
            source,
            Oid::REGTYPE
                | Oid::REGROLE
                | Oid::REGNAMESPACE
                | Oid::REGPROCEDURE
                | Oid::REGOPERATOR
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
    Ok(match value {
        ScalarValueView::Signed { value: n, .. } if source == Oid::MONEY => {
            sql_types::postgres::Money(n).to_string()
        }
        ScalarValueView::Signed { value: n, .. } if source == Oid::PG_LSN => {
            sql_types::postgres::Lsn::unpack(n).to_string()
        }
        ScalarValueView::Signed { value: n, .. } if matches!(source, Oid::XID8 | Oid::OID8) => integer::unpack_unsigned(n).to_string(),
        ScalarValueView::Signed { value: n, .. } if source == Oid::TID => {
            sql_types::postgres::TupleId::unpack(n)
                .ok_or(FunctionError::InvalidText)?
                .to_string()
        }
        ScalarValueView::Signed { value: n, .. } if source == Oid::DATE => {
            use sql_types::postgres::{DateValue, DateStyle};
            let date = i32::try_from(n).ok().and_then(DateValue::from_days)
                .ok_or(FunctionError::InvalidTemporal)?;
            date.text(context.map_or(DateStyle::Iso, |ctx| ctx.services.date_style()))
        }
        ScalarValueView::Signed { value: n, .. }
            if matches!(source, Oid::TIMESTAMP | Oid::TIMESTAMPTZ) =>
        {
            if let Some(text) = Temporal::timestamp_infinity(n) {
                return Ok(text.into());
            }
            use sql_types::postgres::DateStyle;
            let style = context.map_or(DateStyle::Iso, |ctx| ctx.services.date_style());
            let zone = context.and_then(|ctx| ctx.services.time_zone())
                .filter(|_| source == Oid::TIMESTAMPTZ);
            let seconds = sql_types::postgres::timestamp::unix_seconds(n);
            let name = zone.and_then(|tz| tz.abbreviation_at_utc(seconds)).unwrap_or_default();
            let offset = zone.map(|tz| tz.offset_at_utc(seconds)).transpose()?;
            style.timestamp(n, offset.map(|east| (east, name.as_str())))
                .ok_or(FunctionError::InvalidTemporal)?
        }
        ScalarValueView::Signed { value: n, .. } if source == Oid::REGPROC => match context {
            Some(context) => context
                .services
                .procedure_label(Oid(n as u32))?
                .into_owned(),
            None => sql_types::postgres::routines::procedure_label(Oid(n as u32)).into_owned(),
        },
        ScalarValueView::NamedEnum { .. } => value.named_enum_label()?.to_owned(),
        ScalarValueView::Signed { value, .. } if source == Oid::REGCONFIG =>
            sql_types::postgres::SearchConfig::label(value as u32),
        ScalarValueView::Signed { value: 0, .. } if source == Oid::REGTYPE => "-".into(),
        ScalarValueView::Signed { value: n, .. } if source == Oid::REGTYPE => Oid(n as u32)
            .as_builtin()
            .map_or_else(|| n.to_string(), |ty| ty.display_name().into()),
        ScalarValueView::Signed { value: n, .. } if source == Oid::BOOL => (n != 0).to_string(),
        ScalarValueView::Signed { value: n, .. } => n.to_string(),
        ScalarValueView::Float32 { value: n, .. } => sql_types::postgres::FloatText(n).to_string(),
        ScalarValueView::Float64 { value: n, .. } => sql_types::postgres::FloatText(n).to_string(),
        ScalarValueView::Decimal { value: n, .. } => n.to_sql_text(),
        ScalarValueView::Text {
            bytes, collation, ..
        } => {
            let mut result = String::new();
            append_text(&mut result, bytes, collation, source)?;
            if source == Oid::INTERVAL {
                if let Some(ctx) = context {
                    let span = super::extended::interval::parse(&result)?;
                    return Ok(super::extended::interval::format(span, ctx.services.interval_style()));
                }
            }
            result
        }
        ScalarValueView::Binary { bytes, .. } if matches!(source, Oid::BIT | Oid::VARBIT) => {
            std::str::from_utf8(bytes).map_err(|_| FunctionError::InvalidText)?.to_owned()
        }
        ScalarValueView::Binary { bytes, .. } if matches!(source, Oid::MACADDR | Oid::MACADDR8) => {
            sql_types::postgres::mac::MacAddress(bytes).to_string()
        }
        ScalarValueView::Binary { bytes, .. } if source == Oid::UUID => {
            sql_types::postgres::Uuid::from_slice(bytes)
                .map_err(|_| FunctionError::TypeMismatch)?
                .to_string()
        }
        ScalarValueView::Binary { bytes, .. } => {
            bytea_output(bytes, source == Oid::BYTEA && context.is_some_and(|ctx| ctx.services.bytea_escape()))
        }
        _ => return Err(FunctionError::TypeMismatch),
    })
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
            result.push(if value == 0 { 'f' } else { 't' });
        }
        ScalarValueView::Text {
            bytes, collation, ..
        } => append_text(result, bytes, collation, source)?,
        ScalarValueView::NamedEnum { .. } => result.push_str(value.named_enum_label()?),
        ScalarValueView::Float32 { value, .. } => {
            values::write_postgres_float(result, value)
                .map_err(|_| FunctionError::InvalidProgram)?;
        }
        ScalarValueView::Float64 { value, .. } => {
            values::write_postgres_float(result, value)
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
    let source = source_type.base_type().oid();
    let target = result.oid();
    if target == Oid::REGCLASS && value.as_bytes().is_ok() {
        return context.services.relation_reference(&value);
    }
    if matches!(target, Oid::REGROLE | Oid::REGNAMESPACE | Oid::REGPROC) && value.as_bytes().is_ok()
    {
        return context
            .services
            .call(SessionFunction::ObjectId(target), &[value]);
    }
    if target == Oid::TEXT_ARRAY && source_type.enum_element().is_some() {
        let raw = std::str::from_utf8(value.as_bytes()?.ok_or(FunctionError::InvalidText)?)
            .map_err(|_| FunctionError::InvalidText)?;
        return Ok(text(source_type.enum_array_text(raw).ok_or(FunctionError::InvalidText)?));
    }
    if target == Oid::REGTYPE_ARRAY && source == Oid::TEXT_ARRAY {
        let raw = std::str::from_utf8(value.as_bytes()?.ok_or(FunctionError::InvalidText)?)
            .map_err(|_| FunctionError::InvalidText)?;
        let mut array = Array::parse(raw, source).ok_or(FunctionError::InvalidText)?;
        for item in array.elements.iter_mut().flatten() {
            let id = context.services.call(SessionFunction::ObjectId(Oid::REGTYPE), &[text(std::mem::take(item))])?;
            *item = id.as_i64()?.ok_or(FunctionError::InvalidText)?.to_string();
        }
        return Ok(text(array.to_string()));
    }
    if matches!(target, Oid::TEXT | Oid::VARCHAR | Oid::BPCHAR | Oid::TEXT_ARRAY) {
        if matches!(source, Oid::REGCLASS_ARRAY | Oid::REGTYPE_ARRAY) {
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

fn convert_representation(
    context: Option<&FunctionContext<'_>>,
    value: ScalarValue,
    source_type: &SqlType,
    source: Oid,
    result: &SqlType,
) -> Result<ScalarValue, FunctionError> {
    let target = result.builtin().ok_or(FunctionError::InvalidProgram)?;
    let view = value.view(source_type)?;
    let zone = context.and_then(|ctx| ctx.services.time_zone());
    if source == Oid::JSONB && matches!(target,
        Oid::BOOL | Oid::INT2 | Oid::INT4 | Oid::INT8 | Oid::NUMERIC | Oid::FLOAT4 | Oid::FLOAT8)
    {
        let json = value.as_bytes()?.ok_or(FunctionError::TypeMismatch)?;
        let kind = match json {
            b"null" => return Ok(ScalarValue::NULL),
            b"true" | b"false" if target == Oid::BOOL =>
                return Ok(ScalarValue::boolean(json == b"true")),
            b"true" | b"false" => "boolean",
            [b'[', ..] => "array",
            [b'{', ..] => "object",
            [b'"', ..] => "string",
            _ if target == Oid::BOOL => "numeric",
            _ => {
                // JSONB numbers are decimal, including when converted to
                // integers. Going through float8 would change tie rounding.
                let raw = std::str::from_utf8(json).map_err(|_| FunctionError::InvalidText)?;
                let number = ScalarValue::decimal_with_type(&Oid::NUMERIC.sql_type(), Decimal::postgres_input(raw).map_err(FunctionError::Decimal)?)?;
                return convert_representation(context, number, &Oid::NUMERIC.sql_type(), Oid::NUMERIC, result);
            }
        };
        return Err(FunctionError::Function(Box::new(sql_error::Diagnostic::error(
            sql_error::SqlState::INVALID_PARAMETER_VALUE,
            format!("cannot cast jsonb {kind} to type {}", target.display_name()),
        ))));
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
            let raw = std::str::from_utf8(view.as_bytes()?.ok_or(FunctionError::TypeMismatch)?)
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
            let mut clock = super::clock::parse(&input, east).map_err(|why| {
                use sql_error::SqlState;
                let (state, message) = match why {
                    TimeError::Syntax => (SqlState::INVALID_DATETIME_FORMAT,
                        format!(r#"invalid input syntax for type {}: "{input}""#,
                            if target == Oid::TIME { "time" } else { target.display_name() })),
                    TimeError::Range => (SqlState::DATETIME_FIELD_OVERFLOW,
                        format!(r#"date/time field value out of range: "{input}""#)),
                };
                FunctionError::Function(Box::new(sql_error::Diagnostic::error(state, message)))
            })?;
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
            let raw = render(context, view, source)?;
            if !raw.trim_start().starts_with(['[','(']) && !raw.trim().eq_ignore_ascii_case("empty") {
                let mut d=sql_error::Diagnostic::error(sql_error::SqlState::INVALID_TEXT_REPRESENTATION,
                    format!(r#"malformed range literal: "{raw}""#));
                d.detail=Some("Missing left parenthesis or bracket.".into());
                return Err(FunctionError::Function(Box::new(d)));
            }
            let range = sql_types::postgres::Int4Range::parse(&raw).ok_or(FunctionError::InvalidText)?;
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
            let input = std::str::from_utf8(view.as_bytes()?.ok_or(FunctionError::TypeMismatch)?)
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
            let input = std::str::from_utf8(view.as_bytes()?.ok_or(FunctionError::TypeMismatch)?)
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
        Oid::BIT_ARRAY
        | Oid::VARBIT_ARRAY
        | Oid::INET_ARRAY
        | Oid::CIDR_ARRAY
        | Oid::FLOAT4_ARRAY
        | Oid::FLOAT8_ARRAY
        | Oid::INT4_ARRAY
        | Oid::INT8_ARRAY
        | Oid::UUID_ARRAY
        | Oid::BYTEA_ARRAY
        | Oid::TID_ARRAY
        | Oid::CHAR_ARRAY
        | Oid::INT2_VECTOR_ARRAY
        | Oid::XID_ARRAY
        | Oid::OID_VECTOR_ARRAY
        | Oid::TIMESTAMPTZ_ARRAY | Oid::INTERVAL_ARRAY | Oid::TIMESTAMP_ARRAY
        | Oid::INT2_ARRAY
        | Oid::OID_ARRAY
        | Oid::REGCLASS_ARRAY
        | Oid::REGTYPE_ARRAY
        | Oid::POINT_ARRAY
        | Oid::NUMERIC_ARRAY
        | Oid::BOOL_ARRAY
        | Oid::NAME_ARRAY
        | Oid::VARCHAR_ARRAY
        | Oid::BPCHAR_ARRAY
        | Oid::JSON_ARRAY | Oid::JSONB_ARRAY | Oid::JSONPATH_ARRAY
        | Oid::TEXT_ARRAY => {
            let input = render(context, view, source)?;
            let ty = if matches!((source, target), (Oid::INT2_VECTOR, Oid::INT2_ARRAY)
                | (Oid::OID_VECTOR, Oid::REGTYPE_ARRAY)) {
                source
            } else {
                target
            };
            let mut array = if matches!(ty, Oid::BYTEA_ARRAY | Oid::JSON_ARRAY | Oid::JSONPATH_ARRAY | Oid::JSONB_ARRAY | Oid::INTERVAL_ARRAY | Oid::TIMESTAMPTZ_ARRAY | Oid::TIMESTAMP_ARRAY | Oid::XID_ARRAY | Oid::INT2_ARRAY | Oid::INT4_ARRAY | Oid::INT8_ARRAY) {
                let element = ty.array_element().ok_or(FunctionError::InvalidProgram)?;
                let mut items = Vec::new();
                let mut failure = None;
                let dimensions = Array::try_visit(&input, ty, |item| {
                    match item.map(|raw| input_value(context, raw.to_owned(), &element.sql_type())
                        .and_then(|number| postgres_text(&number, element))).transpose()
                    {
                        Ok(value) => { items.push(value); Some(()) }
                        Err(error) => { failure = Some(error); None }
                    }
                }).map_err(|e| failure.unwrap_or_else(|| array_input_error(&input, e)))?;
                Array { dimensions, elements: items }
            } else {
                Array::try_parse(&input, ty).map_err(|e| array_input_error(&input, e))?
            };
            if matches!(target, Oid::BPCHAR_ARRAY | Oid::VARCHAR_ARRAY | Oid::TEXT_ARRAY) {
                for item in array.elements.iter_mut().flatten() {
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
        Oid::JSONPATH => jsonpath_input(&render(context, view, source)?),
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
            check_json_stack(context, &raw)?;
            let normalized = json::postgres::normalize(&raw).map_err(|err| json_error(&raw, err))?;
            Ok(text(normalized))
        }
        Oid::XML => {
            let input = render(context, view, source)?;
            super::xml::check_content(&input)?;
            Ok(text(input))
        }
        Oid::JSON => {
            let raw = render(context, view, source)?;
            check_json_stack(context, &raw)?;
            json::postgres::validate(&raw).map_err(|e| json_error(&raw, e))?;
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
                            | Oid::REGOPERATOR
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
        | Oid::REGOPERATOR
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
                ScalarValueView::Text { bytes, .. } => values::parse_postgres_char(bytes),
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
