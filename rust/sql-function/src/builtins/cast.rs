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
use values::{DateRepresentation, FractionalSecondsMode, Temporal};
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

fn numeric_overflow(ty: &SqlType) -> FunctionError {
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

/// Shift the decimal point before the single typmod rounding step. Never
/// allocate zero padding proportional to an unchecked exponent.
fn numeric_input(input: &str, ty: &SqlType) -> Result<Decimal, DecimalError> {
    let Some((mantissa, exponent)) = input.split_once(['e', 'E']) else {
        return Decimal::parse_literal(input.as_bytes(), ty);
    };
    let magnitude = mantissa.strip_prefix(['-', '+']).unwrap_or(mantissa);
    let (whole, fraction) = magnitude.split_once('.').unwrap_or((magnitude, ""));
    let suffix = exponent.strip_prefix(['-', '+']).unwrap_or(exponent);
    if (whole.is_empty() && fraction.is_empty()) || suffix.is_empty()
        || !whole.bytes().chain(fraction.bytes()).chain(suffix.bytes()).all(|c| c.is_ascii_digit())
    {
        return Err(DecimalError::InvalidLiteral);
    }
    let shift = exponent.parse::<i32>().map_err(|_| DecimalError::OutOfRange)?;
    let digits = format!("{whole}{fraction}");
    let significant = digits.trim_start_matches('0');
    let scale = fraction.len() as i64 - i64::from(shift);
    let width = i64::from(SqlType::MAX_DECIMAL_PRECISION);
    if scale > width || (!significant.is_empty() && significant.len() as i64 - scale.min(0) > width) {
        return Err(DecimalError::OutOfRange);
    }
    let mut normalized = if mantissa.starts_with('-') { String::from("-") } else { String::new() };
    if scale <= 0 {
        if significant.is_empty() { normalized.push('0'); } else {
            normalized.push_str(significant);
            normalized.extend(std::iter::repeat_n('0', (-scale) as usize));
        }
    } else {
        let split = significant.len().saturating_sub(scale as usize);
        normalized.push_str(&significant[..split]);
        normalized.push('.');
        normalized.extend(std::iter::repeat_n('0', (scale as usize).saturating_sub(significant.len())));
        normalized.push_str(&significant[split..]);
    }
    Decimal::parse_literal(normalized.as_bytes(), ty)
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

fn temporal_fields(input: &str) -> &str {
    input.trim_matches(|c: char| c.is_ascii_whitespace()
        || (c.is_ascii_punctuation() && !matches!(c, '+' | '-' | '.')))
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
    if let Error::Escape { kind, end } = error {
        report.detail = Some(match kind {
            EscapeError::HexDigits => r#""\u" must be followed by four hexadecimal digits."#,
            EscapeError::HighSurrogate => "Unicode high surrogate must not follow a high surrogate.",
            EscapeError::LowSurrogate => "Unicode low surrogate must follow a high surrogate.",
            EscapeError::Null => r"\u0000 cannot be converted to text.",
        }.into());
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

pub fn postgres_text(value: &ScalarValue, source: Oid) -> Result<String, FunctionError> {
    render(None, value.view(&source.sql_type())?, source)
}

fn render(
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
            Temporal::DateTime(Some(n))
                .iso_text()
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
            use std::fmt::Write;
            let mut s = String::from("\\x");
            for b in bytes.iter() {
                write!(s, "{b:02x}").unwrap();
            }
            s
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

/// Function-backed pg_cast edges use the prepared argument slots. Typmod
/// procedures may also be invoked directly, with a runtime typmod.
fn expand_interval_clock(input: &str) -> Result<String, FunctionError> {
    let field = input
        .split_ascii_whitespace()
        .find(|v| v.contains(':'))
        .ok_or(FunctionError::InvalidTemporal)?;
    let (first, second) = field
        .split_once(':')
        .ok_or(FunctionError::InvalidTemporal)?;
    let head = first.strip_prefix(['-', '+']).unwrap_or(first);
    let sign = &first[..first.len() - head.len()];
    let digits = |v: &str| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit());
    if !digits(head) {
        return Err(FunctionError::InvalidTemporal);
    }
    let clock = if let Some((sec, fraction)) = second.split_once('.') {
        if !digits(sec) || !digits(fraction) {
            return Err(FunctionError::InvalidTemporal);
        }
        let minutes = head.parse::<u32>().map_err(|_| interval_overflow())?;
        if minutes >= 60 || sec.parse::<u32>().map_err(|_| interval_overflow())? > 60 {
            return Err(interval_overflow());
        }
        format!("{sign}00:{head}:{second}")
    } else {
        if !digits(second) {
            return Err(FunctionError::InvalidTemporal);
        }
        if second.parse::<u32>().map_err(|_| interval_overflow())? >= 60 {
            return Err(interval_overflow());
        }
        format!("{field}:00")
    };
    Ok(input.replacen(field, &clock, 1))
}

/// Use the same input routines for deparsed constants and executed casts.
pub fn literal_output(ty: Oid, input: &str, interval_style: &str) -> Option<String> {
    match ty {
        Oid::UUID => Some(sql_types::postgres::parse_uuid(input.as_bytes())?.to_string()),
        Oid::INTERVAL => {
            let value = parse_interval(input).ok()?;
            if let Some(s) = super::extended::interval::infinity(&value) { return Some(s.into()); }
            Some(match interval_style {
                "postgres_verbose" => value.to_postgres_verbose(),
                "sql_standard" => value.to_sql(),
                "iso_8601" => value.to_iso_8601(),
                _ => value.to_postgres(),
            })
        }
        Oid::BYTEA => {
            use std::fmt::Write;
            let mut out = String::from(r"\x");
            let value = super::extended::bytea::input(input).ok()?;
            for byte in value.as_bytes().ok()?? { write!(out, "{byte:02x}").ok()?; }
            Some(out)
        }
        _ => None,
    }
}

fn parse_interval(input: &str) -> Result<pg_interval::Interval, FunctionError> {
    use pg_interval::Interval;
    if let Some((value, unit)) = input.split_once(char::is_whitespace) {
        if matches!(unit.trim().to_ascii_lowercase().as_str(), "week" | "weeks" | "w") {
            let weeks: f64 = value.parse().map_err(|_| FunctionError::InvalidTemporal)?;
            let days = weeks * 7.0;
            if !days.is_finite() || days.trunc() < i32::MIN as f64 || days.trunc() > i32::MAX as f64 {
                return Err(FunctionError::TemporalFieldOverflow);
            }
            let micros = (days.fract() * 86_400_000_000.0).round_ties_even() as i64;
            return Ok(Interval::new(0, days as i32, micros));
        }
    }
    if input.starts_with('P') {
        return Interval::from_iso(input).map_err(|_| FunctionError::InvalidTemporal);
    }
    if input.starts_with('@') {
        return Interval::from_postgres_verbose(input).map_err(|_| FunctionError::InvalidTemporal);
    }

    let expanded = if input.matches(':').count() == 1 {
        Some(expand_interval_clock(input)?)
    } else {
        None
    };
    let input = expanded.as_deref().unwrap_or(input);
    if !input.contains(['m', 'M', 'u', 'U', 's', 'S', 'h', 'H']) {
        return super::extended::interval::parse(input);
    }

    // pg_interval lacks subsecond units. Keep those fields in integer
    // microseconds and let it parse the remaining calendar and clock fields.
    let mut fields: Vec<&str> = Vec::new();
    let (mut millis, mut micros) = (None, None);
    let mut clock = false;
    for token in input.split_ascii_whitespace() {
        let offset = token
            .find(|ch: char| ch.is_ascii_alphabetic())
            .unwrap_or(token.len());
        let (number, unit) = token.split_at(offset);
        let (slot, scale) =
            match unit.to_ascii_lowercase().as_str() {
                "ms" | "msec" | "msecs" | "msecond" | "mseconds" | "millisecond"
                | "milliseconds" => (&mut millis, 1000),
                "us" | "usec" | "usecs" | "usecond" | "useconds" | "microsecond"
                | "microseconds" => (&mut micros, 1),
                name => {
                    clock |= token.contains(':');
                    let canonical = match name {
                        "s" | "sec" | "secs" | "second" | "seconds" => "seconds",
                        "m" | "min" | "mins" | "minute" | "minutes" => "minutes",
                        "h" | "hr" | "hrs" | "hour" | "hours" => "hours",
                        "month" => "mon",
                        _ => {
                            fields.push(token);
                            continue;
                        }
                    };
                    if !number.is_empty() {
                        fields.push(number);
                    }
                    // A fractional second already specifies both subsecond fields.
                    if canonical == "seconds" {
                        let value = fields.last().copied().unwrap_or("");
                        clock |= value
                            .split_once('.')
                            .is_some_and(|(_, f)| f.bytes().any(|b| b != b'0'));
                    }
                    fields.push(canonical);
                    continue;
                }
            };
        if slot.is_some() {
            return Err(FunctionError::InvalidTemporal);
        }
        let value = if number.is_empty() {
            fields.pop().ok_or(FunctionError::InvalidTemporal)?
        } else {
            number
        };
        *slot = Some(subsecond_micros(value, scale)?);
    }
    if clock && (millis.is_some() || micros.is_some()) {
        return Err(FunctionError::InvalidTemporal);
    }
    let mut interval = if fields.is_empty() {
        Interval::new(0, 0, 0)
    } else {
        Interval::from_postgres(&fields.join(" ")).map_err(|_| FunctionError::InvalidTemporal)?
    };
    interval.microseconds = interval
        .microseconds
        .checked_add(millis.unwrap_or(0))
        .and_then(|n| n.checked_add(micros.unwrap_or(0)))
        .ok_or_else(interval_overflow)?;
    Ok(interval)
}

fn interval_overflow() -> FunctionError {
    FunctionError::Function(Box::new(sql_error::Diagnostic::error(
        sql_error::SqlState::INTERVAL_FIELD_OVERFLOW,
        "interval field value out of range",
    )))
}

fn subsecond_micros(value: &str, scale: i64) -> Result<i64, FunctionError> {
    let (whole, fraction) = value.split_once('.').unwrap_or((value, ""));
    let whole = if whole.is_empty() && value.starts_with('.') {
        0
    } else {
        whole.parse::<i64>().map_err(|e| match e.kind() {
            std::num::IntErrorKind::PosOverflow | std::num::IntErrorKind::NegOverflow => {
                interval_overflow()
            }
            _ => FunctionError::InvalidTemporal,
        })?
    };
    if !fraction.bytes().all(|b| b.is_ascii_digit()) {
        return Err(FunctionError::InvalidTemporal);
    }
    let mut micros = whole.checked_mul(scale).ok_or_else(interval_overflow)?;
    if !fraction.is_empty() {
        // PostgreSQL rounds exact half-microseconds toward zero here.
        let decimal = &value[value.len() - fraction.len() - 1..];
        let scaled = decimal
            .parse::<f64>()
            .map_err(|_| FunctionError::InvalidTemporal)?
            * scale as f64;
        let part = scaled as i64 + i64::from(scaled.fract() > 0.5);
        micros = micros
            .checked_add(if value.starts_with('-') { -part } else { part })
            .ok_or_else(interval_overflow)?;
    }
    Ok(micros)
}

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
    match target {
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
            let range = sql_types::postgres::Int4Range::parse(&render(context, view, source)?)
                .ok_or(FunctionError::InvalidText)?;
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
        Oid::INTERVAL => {
            let input = render(context, view, source)?;
            let input = input.trim();
            if input.is_empty() {
                return Err(FunctionError::InvalidTemporal);
            }
            let interval = parse_interval(input)?;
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
        Oid::INET_ARRAY
        | Oid::CIDR_ARRAY
        | Oid::FLOAT4_ARRAY
        | Oid::FLOAT8_ARRAY
        | Oid::INT4_ARRAY
        | Oid::INT8_ARRAY
        | Oid::UUID_ARRAY
        | Oid::TID_ARRAY
        | Oid::CHAR_ARRAY
        | Oid::INT2_ARRAY
        | Oid::OID_ARRAY
        | Oid::REGCLASS_ARRAY
        | Oid::REGTYPE_ARRAY
        | Oid::NUMERIC_ARRAY
        | Oid::BOOL_ARRAY
        | Oid::NAME_ARRAY
        | Oid::TEXT_ARRAY => {
            let input = render(context, view, source)?;
            let ty = if matches!((source, target), (Oid::INT2_VECTOR, Oid::INT2_ARRAY)
                | (Oid::OID_VECTOR, Oid::REGTYPE_ARRAY)) {
                source
            } else {
                target
            };
            let mut array = if matches!(ty, Oid::INT2_ARRAY | Oid::INT4_ARRAY | Oid::INT8_ARRAY) {
                let element = ty.array_element().ok_or(FunctionError::InvalidProgram)?;
                let mut items = Vec::new();
                let mut failure = None;
                let dimensions = Array::visit(&input, ty, |item| {
                    match item.map(|raw| postgres_input(raw.to_owned(), element, -1)
                        .and_then(|number| postgres_text(&number, element))).transpose()
                    {
                        Ok(value) => { items.push(value); Some(()) }
                        Err(error) => { failure = Some(error); None }
                    }
                }).ok_or_else(|| failure.unwrap_or(FunctionError::InvalidText))?;
                Array { dimensions, elements: items }
            } else {
                Array::parse(&input, ty).ok_or(FunctionError::InvalidText)?
            };
            if target == Oid::NUMERIC_ARRAY {
                for item in array.elements.iter_mut().flatten() {
                    let number = postgres_input(std::mem::take(item), Oid::NUMERIC, -1)?;
                    *item = postgres_text(&number, Oid::NUMERIC)?;
                }
            }
            Ok(text(array.to_string()))
        }
        Oid::ACLITEM => render(context, view, source)?
            .parse::<sql_types::postgres::acl::AclItem>()
            .map(|item| text(item.to_string()))
            .map_err(FunctionError::InvalidAclItem),
        Oid::JSONB if source == Oid::JSONB => Ok(value),
        Oid::JSONB => {
            let raw = render(context, view, source)?;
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
            json::postgres::validate(&raw).map_err(|e| json_error(&raw, e))?;
            // PostgreSQL json retains the original whitespace and duplicate keys.
            Ok(text(raw))
        }
        Oid::DATE | Oid::TIMESTAMP | Oid::TIMESTAMPTZ => {
            if target == source && result.typmod() == source_type.typmod() {
                return Ok(value);
            }
            if matches!(source, Oid::TIMESTAMP | Oid::TIMESTAMPTZ)
                && target != Oid::DATE
                && value
                    .as_i64()?
                    .and_then(Temporal::timestamp_infinity)
                    .is_some()
            {
                return Ok(value);
            }
            let mut literal = if source == Oid::TIMESTAMPTZ && target != source {
                let micros = value.as_i64()?.ok_or(FunctionError::InvalidTemporal)?;
                let offset = zone
                    .map(|z| z.offset_at_utc(micros.div_euclid(1_000_000)))
                    .transpose()?
                    .unwrap_or(0);
                let local = micros
                    .checked_add(i64::from(offset) * 1_000_000)
                    .ok_or(FunctionError::TemporalFieldOverflow)?;
                Temporal::DateTime(Some(local))
                    .iso_text()
                    .ok_or(FunctionError::InvalidTemporal)?
            } else {
                render(context, view, source)?
            };
            // PostgreSQL treats punctuation between date/time fields as
            // separators. Signs and decimal points start their own fields.
            let trimmed = temporal_fields(&literal);
            if trimmed.len() != literal.len() {
                literal = trimmed.to_owned();
            }
            if let Some(ctx) = context {
                if let Some(n) = super::clock::relative_time(&literal, target, ctx.services)? {
                    return Ok(ScalarValue::bigint(n));
                }
            }
            let mut named_zone = None;
            if target == Oid::DATE {
                let order = context.map_or(sql_types::postgres::DateOrder::Mdy, |ctx| ctx.services.date_order());
                return super::clock::date_input(&literal, order).map(ScalarValue::bigint);
            } else {
                if let Some((wall, zone)) = super::clock::geographic_zone(&literal)? {
                    named_zone = Some(zone);
                    literal.truncate(wall.len());
                }
                if let Some(n) = Temporal::parse_timestamp_infinity(literal.as_bytes()) {
                    return Ok(ScalarValue::bigint(n));
                }
            }
            if literal.trim().eq_ignore_ascii_case("epoch") {
                return Ok(ScalarValue::bigint(0));
            }
            if target == Oid::TIMESTAMPTZ && literal.as_bytes().first().is_some_and(u8::is_ascii_alphabetic) {
                if let Some(iso) = super::clock::english_timestamp(&literal) {
                    literal = iso;
                }
            }
            // The traditional PostgreSQL date style has a textual month
            // and the year after the clock. A timestamp without time zone
            // retains the wall fields, even when a zone is present.
            if target == Oid::TIMESTAMP && literal.as_bytes().first().is_some_and(u8::is_ascii_alphabetic) {
                let wall = literal.trim_end();
                let wall = wall.rsplit_once(' ').and_then(|(prefix, zone)| {
                    (zone.eq_ignore_ascii_case("UTC") || zone.eq_ignore_ascii_case("GMT"))
                        .then_some(prefix)
                }).unwrap_or(wall);
                if let Ok(dt) = jiff::civil::DateTime::strptime("%a %b %d %T%.f %Y", wall) {
                    literal = dt.strftime("%Y-%m-%d %T%.6f").to_string();
                }
            }
            // PG accepts single-digit month/day fields. Normalize at the
            // SQL boundary so storage still consumes canonical literals.
            if (8..10).contains(&literal.len()) {
                let mut fields = literal.split('-');
                if let (Some(y), Some(m), Some(d), None) =
                    (fields.next(), fields.next(), fields.next(), fields.next())
                {
                    if y.len() == 4
                        && (1..=2).contains(&m.len())
                        && (1..=2).contains(&d.len())
                        && [y, m, d]
                            .iter()
                            .all(|v| v.bytes().all(|b| b.is_ascii_digit()))
                    {
                        literal = format!("{y}-{m:0>2}-{d:0>2}");
                    }
                }
            }
            let ty = {
                if literal.len() == 10 {
                    literal.push_str(" 00:00:00");
                } else if target == Oid::TIMESTAMP && literal.len() == 16 {
                    literal.push_str(":00");
                }
                let precision = sql_types::FractionalSecondsPrecision::new(
                    result.typmod().try_into().unwrap_or(6),
                )
                .ok_or(FunctionError::InvalidTemporal)?;
                if target == Oid::TIMESTAMPTZ {
                    let zone = if source == Oid::TIMESTAMPTZ {
                        None
                    } else if let Some(ref explicit) = named_zone {
                        Some(explicit as &dyn values::TimestampTimeZone)
                    } else {
                        zone
                    };
                    return Temporal::parse_timestamptz(literal.as_bytes(), precision, zone)
                        .map(ScalarValue::bigint)
                        .ok_or(FunctionError::InvalidTemporal);
                }
                sql_types::TemporalType::DateTime(precision)
            };
            match Temporal::parse_canonical_literal(
                literal.as_bytes(),
                ty,
                DateRepresentation::Epoch,
                FractionalSecondsMode::Truncate,
            ) {
                Some(Temporal::Date(Some(n))) => Ok(ScalarValue::bigint(n.into())),
                Some(Temporal::DateTime(Some(n))) => Ok(ScalarValue::bigint(n)),
                _ if literal.as_bytes().get(4) == Some(&b'-')
                    && literal.as_bytes().get(7) == Some(&b'-') =>
                {
                    Err(FunctionError::TemporalFieldOverflow)
                }
                _ => Err(FunctionError::InvalidTemporal),
            }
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
                        return Err(FunctionError::IntegerDomainOutOfRange);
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
                            | Oid::REGNAMESPACE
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
        | Oid::REGNAMESPACE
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
        Oid::TEXT | Oid::NAME | Oid::VARCHAR | Oid::BPCHAR => {
            let mut s = if source == Oid::TIMESTAMPTZ
                && value
                    .as_i64()?
                    .and_then(Temporal::timestamp_infinity)
                    .is_none()
            {
                let micros = value.as_i64()?.ok_or(FunctionError::InvalidTemporal)?;
                let offset = zone
                    .map(|z| z.offset_at_utc(micros.div_euclid(1_000_000)))
                    .transpose()?
                    .unwrap_or(0);
                Temporal::timestamptz_text(micros, offset).ok_or(FunctionError::InvalidTemporal)?
            } else {
                render(context, view, source)?
            };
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
                    numeric_input(render(context, view, source)?.trim(), result)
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
