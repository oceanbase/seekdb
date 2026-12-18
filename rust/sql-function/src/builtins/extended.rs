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

use crate::builtins::cast::postgres_text as render;
use crate::{FunctionCall, FunctionError as Error};
use sql_types::{postgres::Array, Oid};
use values::{Decimal, ScalarValue, ScalarValueView, Temporal};

pub(super) mod bytea;
pub mod interval;
pub mod time_zone;

fn text(value: String) -> ScalarValue {
    ScalarValue::from_bytes(&Oid::TEXT.sql_type(), value.as_bytes()).expect("UTF-8 text")
}

fn apply_power(base: f64, exponent: f64) -> Result<ScalarValue, Error> {
    use sql_error::{Diagnostic, SqlState};

    let invalid = |message| {
        Error::Function(Box::new(Diagnostic::error(
            SqlState::INVALID_ARGUMENT_FOR_POWER_FUNCTION,
            message,
        )))
    };
    if base == 0.0 && exponent < 0.0 {
        return Err(invalid("zero raised to a negative power is undefined"));
    }
    if base < 0.0 && exponent.is_finite() && exponent.trunc() != exponent {
        return Err(invalid(
            "a negative number raised to a non-integer power yields a complex result",
        ));
    }
    let result = base.powf(exponent);
    if base.is_finite() && exponent.is_finite() {
        let message = if result.is_infinite() {
            "value out of range: overflow"
        } else if result == 0.0 && base != 0.0 {
            "value out of range: underflow"
        } else {
            return Ok(ScalarValue::double(result));
        };
        return Err(Error::Function(Box::new(Diagnostic::error(
            SqlState::NUMERIC_VALUE_OUT_OF_RANGE,
            message,
        ))));
    }
    Ok(ScalarValue::double(result))
}

fn apply_timestamp_difference(
    left: &ScalarValue,
    right: &ScalarValue,
) -> Result<ScalarValue, Error> {
    let (Some(left), Some(right)) = (left.as_i64()?, right.as_i64()?) else {
        return Ok(ScalarValue::NULL);
    };
    if Temporal::timestamp_infinity(left).is_some() || Temporal::timestamp_infinity(right).is_some()
    {
        return Err(Error::TemporalFieldOverflow);
    }
    let diff = left
        .checked_sub(right)
        .ok_or(Error::TemporalFieldOverflow)?;
    const DAY: i64 = 86_400_000_000;
    let days = i32::try_from(diff / DAY).map_err(|_| Error::TemporalFieldOverflow)?;
    Ok(text(
        pg_interval::Interval::new(0, days, diff % DAY).to_postgres(),
    ))
}

const MICROS_PER_DAY: i64 = 86_400_000_000;

fn shift_date(
    date: &ScalarValue,
    days: &ScalarValue,
    subtract: bool,
) -> Result<ScalarValue, Error> {
    let start = date.as_i64()?.ok_or(Error::TypeMismatch)?;
    let n = days.as_i64()?.ok_or(Error::TypeMismatch)?;
    let shifted = if subtract {
        start.checked_sub(n)
    } else {
        start.checked_add(n)
    }
    .ok_or(Error::TemporalFieldOverflow)?;
    let micros = shifted
        .checked_mul(MICROS_PER_DAY)
        .ok_or(Error::TemporalFieldOverflow)?;
    values::CalendarDateTime::from_epoch(Some(micros)).ok_or(Error::TemporalFieldOverflow)?;
    Ok(ScalarValue::bigint(shifted))
}

fn apply_extract(
    source: Oid,
    field: &ScalarValue,
    value: &ScalarValue,
    zone: Option<&dyn values::TimestampTimeZone>,
) -> Result<ScalarValue, Error> {
    let field = field
        .as_bytes()?
        .ok_or(Error::TypeMismatch)?
        .to_ascii_lowercase();
    let unsupported = || {
        Error::Function(Box::new(sql_error::Diagnostic::error(
            sql_error::SqlState::FEATURE_NOT_SUPPORTED,
            "unit not supported for this temporal type",
        )))
    };
    let integer =
        |n: i64| ScalarValue::decimal(Decimal::from_integer(n.into())).map_err(Error::from);
    let micros = if source == Oid::INTERVAL {
        let bytes = value.as_bytes()?.ok_or(Error::TypeMismatch)?;
        let raw = std::str::from_utf8(bytes).map_err(|_| Error::InvalidText)?;
        let interval =
            pg_interval::Interval::from_postgres(raw).map_err(|_| Error::InvalidTemporal)?;
        if field == b"hour" {
            // Interval hours retain their sign and are not reduced modulo 24.
            return integer(interval.microseconds / 3_600_000_000);
        }
        if field != b"epoch" {
            return Err(unsupported());
        }
        let months = i128::from(interval.months);
        let days = i128::from(interval.days) + months % 12 * 30;
        ((months / 12 * 31_557_600 + days * 86_400) * 1_000_000) + i128::from(interval.microseconds)
    } else {
        let raw = value.as_i64()?.ok_or(Error::TypeMismatch)?;
        if source == Oid::DATE && field == b"epoch" {
            return integer(
                raw.checked_mul(86_400)
                    .ok_or(Error::TemporalFieldOverflow)?,
            );
        }
        if field != b"epoch" {
            let local = if source == Oid::TIMESTAMPTZ {
                let offset = zone
                    .map(|z| z.offset_at_utc(raw.div_euclid(1_000_000)))
                    .transpose()?
                    .unwrap_or(0);
                raw.checked_add(i64::from(offset) * 1_000_000)
                    .ok_or(Error::TemporalFieldOverflow)?
            } else {
                raw
            };
            let days = if source == Oid::DATE {
                raw
            } else {
                local.div_euclid(MICROS_PER_DAY)
            };
            // Unix day zero was Thursday. ISO weeks start on Monday.
            return match field.as_slice() {
                b"hour" if source != Oid::DATE => {
                    integer(local.rem_euclid(MICROS_PER_DAY) / 3_600_000_000)
                }
                b"day" => {
                    let time = days.checked_mul(MICROS_PER_DAY).ok_or(Error::TemporalFieldOverflow)?;
                    let date = values::CalendarDateTime::from_epoch(Some(time)).ok_or(Error::TemporalFieldOverflow)?;
                    integer(i64::from(date.date.day))
                }
                b"isodow" => integer((days + 3).rem_euclid(7) + 1),
                b"dow" => integer((days + 4).rem_euclid(7)),
                _ => Err(unsupported()),
            };
        }
        i128::from(raw)
    };
    let sign = if micros < 0 { "-" } else { "" };
    let magnitude = micros.unsigned_abs();
    crate::conversion::postgres_input(
        format!(
            "{sign}{}.{:06}",
            magnitude / 1_000_000,
            magnitude % 1_000_000
        ),
        Oid::NUMERIC,
        -1,
    )
}

fn shift_timestamp(
    timestamp: &ScalarValue,
    delta: &ScalarValue,
    subtract: bool,
    zone: Option<&dyn values::TimestampTimeZone>,
) -> Result<ScalarValue, Error> {
    use values::CalendarDateTime;
    let (Some(mut utc), Some(bytes)) = (timestamp.as_i64()?, delta.as_bytes()?) else {
        return Ok(ScalarValue::NULL);
    };
    let input = std::str::from_utf8(bytes).map_err(|_| Error::InvalidText)?;
    let interval = interval::parse(input)?;
    if interval::infinity(&interval).is_some() {
        let end = if (interval.months < 0) != subtract {
            i64::MIN
        } else {
            i64::MAX
        };
        if Temporal::timestamp_infinity(utc).is_some() && utc != end {
            return Err(Error::TemporalFieldOverflow);
        }
        return Ok(ScalarValue::bigint(end));
    }
    if Temporal::timestamp_infinity(utc).is_some() {
        return Ok(ScalarValue::bigint(utc));
    }
    let sign = if subtract { -1i64 } else { 1 };
    let checked = |v: Option<i64>| v.ok_or(Error::TemporalFieldOverflow);
    // Months and days advance the local calendar separately. Resolve the
    // offset anew after each step so a day can span a DST transition.
    for (months, days) in [(interval.months, 0), (0, interval.days)] {
        if months == 0 && days == 0 {
            continue;
        }
        let offset = zone
            .map(|z| z.offset_at_utc(utc.div_euclid(1_000_000)))
            .transpose()?
            .unwrap_or(0);
        let local = checked(utc.checked_add(i64::from(offset) * 1_000_000))?;
        let next = if months != 0 {
            let civil = CalendarDateTime::from_epoch(Some(local))
                .and_then(|v| v.add_months(sign * i64::from(months)))
                .ok_or(Error::TemporalFieldOverflow)?;
            checked(civil.to_epoch()?)?
        } else {
            let delta = checked((sign * i64::from(days)).checked_mul(86_400_000_000))?;
            checked(local.checked_add(delta))?
        };
        let offset = zone
            .map(|z| z.offset_at_local(next.div_euclid(1_000_000)))
            .transpose()?
            .unwrap_or(0);
        utc = checked(next.checked_sub(i64::from(offset) * 1_000_000))?;
    }
    let result = checked(utc.checked_add(checked(interval.microseconds.checked_mul(sign))?))?;
    CalendarDateTime::from_epoch(Some(result)).ok_or(Error::TemporalFieldOverflow)?;
    Ok(ScalarValue::bigint(result))
}

fn apply_convert_to(
    value: ScalarValue,
    encoding: ScalarValueView<'_>,
) -> Result<ScalarValue, Error> {
    use sql_error::{Diagnostic, SqlState};
    use sql_types::postgres::Encoding;
    let name = std::str::from_utf8(encoding.as_bytes()?.ok_or(Error::TypeMismatch)?)
        .map_err(|_| Error::InvalidText)?;
    match Encoding::parse(name) {
        // Text already holds validated UTF-8. Neither target interprets bytea escape syntax.
        Some(Encoding::Utf8 | Encoding::SqlAscii) => Ok(value),
        Some(Encoding::Latin1) => {
            let bytes = value.as_bytes()?.ok_or(Error::TypeMismatch)?;
            let input = std::str::from_utf8(bytes).map_err(|_| Error::InvalidText)?;
            let mut output = Vec::with_capacity(bytes.len());
            for ch in input.chars() {
                let byte = u8::try_from(ch as u32).map_err(|_| {
                    let sequence = ch.encode_utf8(&mut [0; 4]).as_bytes().iter()
                        .map(|byte| format!("0x{byte:02x}")).collect::<Vec<_>>().join(" ");
                    Error::Function(Box::new(Diagnostic::error(SqlState::UNTRANSLATABLE_CHARACTER,
                        format!(r#"character with byte sequence {sequence} in encoding "UTF8" has no equivalent in encoding "LATIN1""#))))
                })?;
                output.push(byte);
            }
            Ok(ScalarValue::binary(output.into()))
        }
        None => Err(Error::Function(Box::new(Diagnostic::error(
            SqlState::INVALID_PARAMETER_VALUE,
            format!(r#"invalid destination encoding name "{name}""#),
        )))),
    }
}

fn apply_encode(data: &ScalarValue, format: &ScalarValue) -> Result<ScalarValue, Error> {
    use base64::{engine::general_purpose::STANDARD, Engine};
    use std::fmt::Write;
    let bytes = data.as_bytes()?.ok_or(Error::TypeMismatch)?;
    let format = std::str::from_utf8(format.as_bytes()?.ok_or(Error::TypeMismatch)?)
        .map_err(|_| Error::InvalidText)?;
    let mut output = String::new();
    if format.eq_ignore_ascii_case("base64") {
        // PG wraps every 19 complete groups, including a final full line.
        // Padding on a short final group never introduces a newline.
        for line in bytes.chunks(57) {
            STANDARD.encode_string(line, &mut output);
            if line.len() == 57 {
                output.push('\n');
            }
        }
    } else if format.eq_ignore_ascii_case("hex") {
        output.reserve(bytes.len() * 2);
        for byte in bytes {
            write!(output, "{byte:02x}").unwrap();
        }
    } else if format.eq_ignore_ascii_case("escape") {
        for &byte in bytes {
            match byte {
                0 | 128..=255 => write!(output, "\\{byte:03o}").unwrap(),
                b'\\' => output.push_str("\\\\"),
                _ => output.push(char::from(byte)),
            }
        }
    } else {
        return Err(Error::Function(Box::new(sql_error::Diagnostic::error(
            sql_error::SqlState::INVALID_PARAMETER_VALUE,
            format!(r#"unrecognized encoding: "{format}""#),
        ))));
    }
    Ok(text(output))
}

fn json_input(value: &ScalarValue) -> Result<&str, Error> {
    std::str::from_utf8(value.as_bytes()?.ok_or(Error::TypeMismatch)?)
        .map_err(|_| Error::InvalidText)
}

fn apply_jsonb_concat(left: &ScalarValue, right: &ScalarValue) -> Result<ScalarValue, Error> {
    json::postgres::concat(json_input(left)?, json_input(right)?)
        .map(text)
        .map_err(|_| Error::InvalidText)
}

fn apply_jsonb_contains(document: &ScalarValue, query: &ScalarValue) -> Result<ScalarValue, Error> {
    json::postgres::contains(json_input(document)?, json_input(query)?)
        .map(ScalarValue::boolean)
        .map_err(|_| Error::InvalidText)
}

fn apply_jsonb_exists(document: &ScalarValue, key: &ScalarValue) -> Result<ScalarValue, Error> {
    let raw = std::str::from_utf8(document.as_bytes()?.ok_or(Error::TypeMismatch)?)
        .map_err(|_| Error::InvalidText)?;
    let key = std::str::from_utf8(key.as_bytes()?.ok_or(Error::TypeMismatch)?)
        .map_err(|_| Error::InvalidText)?;
    Ok(ScalarValue::boolean(
        json::postgres::exists(raw, key).map_err(|_| Error::InvalidText)?,
    ))
}

fn json_field(
    document: &ScalarValue,
    key: &ScalarValue,
    subscript: Oid,
    as_text: bool,
    jsonb: bool,
) -> Result<ScalarValue, Error> {
    use json::postgres::Subscript;
    let raw = std::str::from_utf8(document.as_bytes()?.ok_or(Error::TypeMismatch)?)
        .map_err(|_| Error::InvalidText)?;
    if subscript == Oid::TEXT_ARRAY {
        let path = std::str::from_utf8(key.as_bytes()?.ok_or(Error::TypeMismatch)?)
            .map_err(|_| Error::InvalidText)?;
        let path = Array::parse(path, subscript).ok_or(Error::InvalidText)?;
        return Ok(json::postgres::extract_path(raw, &path.elements, as_text)
            .map_err(|_| Error::InvalidText)?
            .map_or(ScalarValue::NULL, text));
    }
    let selector = match subscript {
        Oid::INT4 => Subscript::Element(key.as_i64()?.ok_or(Error::TypeMismatch)?),
        Oid::TEXT => Subscript::Field(
            std::str::from_utf8(key.as_bytes()?.ok_or(Error::TypeMismatch)?)
                .map_err(|_| Error::InvalidText)?,
        ),
        _ => return Err(Error::InvalidProgram),
    };
    Ok(json::postgres::extract(raw, selector, as_text, jsonb)
        .map_err(|_| Error::InvalidText)?
        .map_or(ScalarValue::NULL, text))
}

/// PostgreSQL expands \& and \1 through \9 in replacement strings.
/// Literal dollar signs have no special meaning here.
pub fn regexp_replace(
    input: &str,
    pattern: &str,
    replacement: &str,
    flags: &str,
) -> Result<String, sql_error::Diagnostic> {
    use sql_error::{Diagnostic, SqlState};
    let mut global = false;
    let mut literal = false;
    let mut insensitive = false;
    let mut dot_newline = true;
    let mut multiline = false;
    let mut expanded = false;
    for flag in flags.chars() {
        match flag {
            'g' => global = true,
            'i' => insensitive = true,
            'c' => insensitive = false,
            'q' => literal = true,
            'x' => expanded = true,
            't' => expanded = false,
            'n' | 'm' | 'p' | 's' | 'w' => {
                dot_newline = matches!(flag, 's' | 'w');
                multiline = matches!(flag, 'n' | 'm' | 'w');
            }
            _ => {
                return Err(Diagnostic::error(
                    SqlState::INVALID_PARAMETER_VALUE,
                    format!("invalid regular expression option: \"{flag}\""),
                ))
            }
        }
    }
    let escaped;
    let pattern = if literal {
        escaped = regex::escape(pattern);
        &escaped
    } else {
        pattern
    };
    let re = regex::RegexBuilder::new(pattern)
        .case_insensitive(insensitive)
        .dot_matches_new_line(dot_newline)
        .multi_line(multiline)
        .ignore_whitespace(expanded && !literal)
        .build()
        .map_err(|_| {
            Diagnostic::error(
                SqlState::INVALID_REGULAR_EXPRESSION,
                "invalid regular expression",
            )
        })?;
    let mut result = String::new();
    let mut end = 0;
    for group in re.captures_iter(input) {
        let matched = group.get(0).unwrap();
        result.push_str(&input[end..matched.start()]);
        let mut chars = replacement.chars();
        while let Some(ch) = chars.next() {
            if ch != '\\' {
                result.push(ch);
                continue;
            }
            match chars.next() {
                Some('&') => result.push_str(matched.as_str()),
                Some(n @ '1'..='9') => {
                    if let Some(value) = group.get(n as usize - '0' as usize) {
                        result.push_str(value.as_str());
                    }
                }
                Some('\\') | None => result.push('\\'),
                Some(other) => {
                    result.push('\\');
                    result.push(other);
                }
            }
        }
        end = matched.end();
        if !global {
            break;
        }
    }
    result.push_str(&input[end..]);
    Ok(result)
}

/// PostgreSQL stores months, days and sub-day microseconds independently.
pub fn make_interval(
    [years, months, weeks, days, hours, minutes]: [i32; 6],
    seconds: f64,
) -> Option<ScalarValue> {
    let months = years.checked_mul(12)?.checked_add(months)?;
    let days = weeks.checked_mul(7)?.checked_add(days)?;
    let micros = (seconds * 1_000_000.0).round_ties_even();
    if !(i64::MIN as f64..-(i64::MIN as f64)).contains(&micros) {
        return None;
    }
    let base = (i64::from(hours) * 60 + i64::from(minutes)).checked_mul(60_000_000)?;
    let time = base.checked_add(micros as i64)?;
    Some(interval::value_of(pg_interval::Interval::new(
        months, days, time,
    )))
}

fn array_push(
    ty: Oid,
    prepend: bool,
    left: &ScalarValue,
    right: &ScalarValue,
) -> Result<ScalarValue, Error> {
    let (input, item) = if prepend {
        (right, left)
    } else {
        (left, right)
    };
    let raw =
        std::str::from_utf8(input.as_bytes()?.unwrap_or(b"{}")).map_err(|_| Error::InvalidText)?;
    let mut array = Array::parse(raw, ty).ok_or(Error::InvalidText)?;
    let element = ty.array_element().ok_or(Error::InvalidProgram)?;
    let value = if item.is_null() {
        None
    } else {
        Some(render(item, element)?)
    };
    if array.dimensions.len() > 1 { return Err(Error::InvalidText); }
    if prepend {
        array.elements.insert(0, value);
    } else {
        array.elements.push(value);
    }
    Ok(text(Array::vector(array.lower(), array.elements).to_string()))
}

pub(crate) fn md5(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    Ok(text(format!(
        "{:x}",
        md5::compute(call.value(0)?.as_bytes()?.ok_or(Error::TypeMismatch)?)
    )))
}

pub(crate) fn hash_text(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    let bytes = call.value(0)?.as_bytes()?.ok_or(Error::TypeMismatch)?;
    let hash = sql_types::postgres::hash_bytes_extended(bytes, 0);
    Ok(ScalarValue::bigint(hash as i32 as i64))
}

pub(crate) fn hash_text_extended(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    let bytes = call.value(0)?.as_bytes()?.ok_or(Error::TypeMismatch)?;
    let hash = sql_types::postgres::hash_bytes_extended(
        bytes,
        call.value(1)?.as_i64()?.ok_or(Error::TypeMismatch)? as u64,
    );
    Ok(ScalarValue::bigint(hash as i64))
}

pub(crate) fn sleep(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    let value = call.view(0)?.to_double()?;
    if value > 0.0 {
        let duration =
            std::time::Duration::try_from_secs_f64(value).unwrap_or(std::time::Duration::MAX);
        call.context().services.mark_sleeping(true);
        let result = call.context().control.sleep(duration);
        call.context().services.mark_sleeping(false);
        result?;
    }
    Ok(ScalarValue::binary(Default::default()))
}

pub(crate) fn clock_timestamp(_call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    let elapsed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|_| Error::TemporalFieldOverflow)?;
    let micros = i64::try_from(elapsed.as_micros()).map_err(|_| Error::TemporalFieldOverflow)?;
    Ok(ScalarValue::bigint(micros))
}

pub(crate) fn random_uuid(_call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    let id = uuid_generator::generate_v4().map_err(|_| Error::RandomSourceUnavailable)?;
    Ok(ScalarValue::from_bytes(
        &sql_types::Oid::UUID.sql_type(),
        id.as_bytes(),
    )?)
}

pub(crate) fn json_array_length(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    let value = call.value(0)?;

    let input = std::str::from_utf8(value.as_bytes()?.ok_or(Error::TypeMismatch)?)
        .map_err(|_| Error::InvalidText)?
        .trim_start();
    if !input.starts_with('[') {
        let message = if input.starts_with('{') {
            "cannot get array length of a non-array"
        } else {
            "cannot get array length of a scalar"
        };
        return Err(Error::Function(Box::new(sql_error::Diagnostic::error(
            sql_error::SqlState::INVALID_PARAMETER_VALUE,
            message,
        ))));
    }
    let n = json::postgres::array_length(input).map_err(|_| Error::InvalidText)?;
    Ok(ScalarValue::bigint(n as i64))
}

pub(crate) fn json_type_of(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    let value = call.value(0)?;

    let input = std::str::from_utf8(value.as_bytes()?.ok_or(Error::TypeMismatch)?)
        .map_err(|_| Error::InvalidText)?;
    let kind = match input.trim_start().as_bytes().first() {
        Some(b'{') => "object",
        Some(b'[') => "array",
        Some(b'"') => "string",
        Some(b't' | b'f') => "boolean",
        Some(b'n') => "null",
        Some(b'-' | b'0'..=b'9') => "number",
        _ => return Err(Error::InvalidText),
    };
    Ok(text(kind.to_string()))
}

pub(crate) fn column_size(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    let value = call.value(0)?;
    let source = call.argument_type(0)?.base_type().oid();

    let width = match source {
        Oid::JSONB => {
            let raw = std::str::from_utf8(value.as_bytes()?.ok_or(Error::TypeMismatch)?)
                .map_err(|_| Error::InvalidText)?;
            json::postgres::binary_size(raw).map_err(|_| Error::InvalidText)?
        }
        Oid::JSON | Oid::TEXT | Oid::VARCHAR | Oid::BYTEA => {
            4 + value.as_bytes()?.ok_or(Error::TypeMismatch)?.len()
        }
        oid if oid.len_bytes() > 0 => oid.len_bytes() as usize,
        _ => {
            return Err(Error::Function(Box::new(sql_error::Diagnostic::error(
                sql_error::SqlState::FEATURE_NOT_SUPPORTED,
                "unsupported type for pg_column_size",
            ))))
        }
    };
    // A short, uncompressed varlena in a tuple has a one-byte header
    // when its payload and that header fit in seven bits.
    let packed = call.info.stored_input && source.len_bytes() == -1 && width <= 130;
    let width = if packed { width - 3 } else { width };
    Ok(ScalarValue::integer(
        i32::try_from(width).map_err(|_| Error::IntegerDomainOutOfRange)?,
    ))
}

pub(crate) fn jsonb_strip_nulls(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    let value = call.value(0)?;

    let input = std::str::from_utf8(value.as_bytes()?.ok_or(Error::TypeMismatch)?)
        .map_err(|_| Error::InvalidText)?;
    Ok(text(
        json::postgres::strip_nulls(input, call.value(1)?.as_i64()? == Some(1)).map_err(|_| Error::InvalidText)?,
    ))
}

pub(crate) fn power(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    apply_power(call.view(0)?.to_double()?, call.view(1)?.to_double()?)
}

pub(crate) fn convert_to(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    apply_convert_to(call.value(0)?.clone(), call.view(1)?)
}

pub(crate) fn sha224(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    use sha2::Digest;
    let data = call.view(0)?.as_bytes()?.ok_or(Error::TypeMismatch)?;
    Ok(ScalarValue::binary(
        sha2::Sha224::digest(data).as_slice().into(),
    ))
}

pub(crate) fn sha256(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    use sha2::Digest;
    let data = call.view(0)?.as_bytes()?.ok_or(Error::TypeMismatch)?;
    Ok(ScalarValue::binary(
        sha2::Sha256::digest(data).as_slice().into(),
    ))
}

pub(crate) fn sha384(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    use sha2::Digest;
    let data = call.view(0)?.as_bytes()?.ok_or(Error::TypeMismatch)?;
    Ok(ScalarValue::binary(
        sha2::Sha384::digest(data).as_slice().into(),
    ))
}

pub(crate) fn sha512(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    use sha2::Digest;
    let data = call.view(0)?.as_bytes()?.ok_or(Error::TypeMismatch)?;
    Ok(ScalarValue::binary(
        sha2::Sha512::digest(data).as_slice().into(),
    ))
}

pub(crate) fn get_byte(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    bytea::get_byte(call.value(0)?, call.value(1)?)
}

pub(crate) fn decode(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    bytea::decode(call.value(0)?, call.value(1)?)
}

pub(crate) fn encode(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    apply_encode(call.value(0)?, call.value(1)?)
}

pub(crate) fn cardinality(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    let value = call.value(0)?;
    let source = call.argument_type(0)?.base_type().oid();

    let input = std::str::from_utf8(value.as_bytes()?.ok_or(Error::TypeMismatch)?)
        .map_err(|_| Error::InvalidText)?;
    let array = Array::parse(input, source).ok_or(Error::InvalidText)?;
    Ok(ScalarValue::bigint(array.elements.len() as i64))
}

pub(crate) fn date_trunc(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    time_zone::truncate(call.value(0)?, call.value(1)?, None)
}

pub(crate) fn date_trunc_zoned(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    time_zone::truncate(
        call.value(0)?,
        call.value(1)?,
        call.context().services.time_zone(),
    )
}

pub(crate) fn timezone_local(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    time_zone::convert(call.value(0)?, call.value(1)?, true)
}

pub(crate) fn timezone_utc(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    time_zone::convert(call.value(0)?, call.value(1)?, false)
}

pub(crate) fn extract(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    apply_extract(
        call.argument_type(1)?.oid(),
        call.value(0)?,
        call.value(1)?,
        call.context().services.time_zone(),
    )
}

pub(crate) fn extract_zoned(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    apply_extract(
        call.argument_type(1)?.oid(),
        call.value(0)?,
        call.value(1)?,
        call.context().services.time_zone(),
    )
}

pub(crate) fn array_append(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    array_push(
        call.return_type().oid(),
        false,
        call.value(0)?,
        call.value(1)?,
    )
}

pub(crate) fn array_prepend(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    array_push(
        call.return_type().oid(),
        true,
        call.value(0)?,
        call.value(1)?,
    )
}

pub(crate) fn int2shl(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    let a = call.value(0)?.as_i64()?.ok_or(Error::TypeMismatch)?;
    let b = call.int4(1)?;
    Ok(ScalarValue::bigint(
        (a as i32).wrapping_shl(b as u32) as i16 as i64,
    ))
}

pub(crate) fn int4shl(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    let a = call.value(0)?.as_i64()?.ok_or(Error::TypeMismatch)?;
    let b = call.int4(1)?;
    Ok(ScalarValue::bigint(
        (a as i32).wrapping_shl(b as u32) as i32 as i64,
    ))
}

pub(crate) fn int8shl(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    let a = call.value(0)?.as_i64()?.ok_or(Error::TypeMismatch)?;
    let b = call.int4(1)?;
    Ok(ScalarValue::bigint(
        (a as i64).wrapping_shl(b as u32) as i64 as i64,
    ))
}

fn jsonb_path(call: &FunctionCall<'_>, as_text: bool) -> Result<ScalarValue, Error> {
    // Operators pass a single text[] key. A named variadic call supplies
    // the already coerced text arguments individually.
    if call.argument_type(1)?.oid() == Oid::TEXT_ARRAY {
        return json_field(call.value(0)?, call.value(1)?, Oid::TEXT_ARRAY, as_text, true);
    }
    let document = call.text(0)?;
    let path = (1..call.arguments().len())
        .map(|i| call.text(i).map(|key| Some(key.into_owned())))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(json::postgres::extract_path(&document, &path, as_text)
        .map_err(|_| Error::InvalidText)?
        .map_or(ScalarValue::NULL, text))
}

pub(crate) fn jsonb_extract_path(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    jsonb_path(call, false)
}

pub(crate) fn jsonb_extract_path_text(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    jsonb_path(call, true)
}

pub(crate) fn json_object_field(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    json_field(
        call.value(0)?,
        call.value(1)?,
        call.argument_type(1)?.oid(),
        false,
        false,
    )
}

pub(crate) fn json_object_field_text(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    json_field(
        call.value(0)?,
        call.value(1)?,
        call.argument_type(1)?.oid(),
        true,
        false,
    )
}

pub(crate) fn json_array_element(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    json_field(
        call.value(0)?,
        call.value(1)?,
        call.argument_type(1)?.oid(),
        false,
        false,
    )
}

pub(crate) fn json_array_element_text(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    json_field(
        call.value(0)?,
        call.value(1)?,
        call.argument_type(1)?.oid(),
        true,
        false,
    )
}

pub(crate) fn jsonb_object_field(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    json_field(
        call.value(0)?,
        call.value(1)?,
        call.argument_type(1)?.oid(),
        false,
        true,
    )
}

pub(crate) fn jsonb_object_field_text(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    json_field(
        call.value(0)?,
        call.value(1)?,
        call.argument_type(1)?.oid(),
        true,
        true,
    )
}

pub(crate) fn jsonb_array_element(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    json_field(
        call.value(0)?,
        call.value(1)?,
        call.argument_type(1)?.oid(),
        false,
        true,
    )
}

pub(crate) fn jsonb_array_element_text(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    json_field(
        call.value(0)?,
        call.value(1)?,
        call.argument_type(1)?.oid(),
        true,
        true,
    )
}

pub(crate) fn jsonb_concat(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    apply_jsonb_concat(call.value(0)?, call.value(1)?)
}

pub(crate) fn jsonb_contains(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    apply_jsonb_contains(call.value(0)?, call.value(1)?)
}

pub(crate) fn jsonb_contained(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    apply_jsonb_contains(call.value(1)?, call.value(0)?)
}

pub(crate) fn jsonb_exists(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    apply_jsonb_exists(call.value(0)?, call.value(1)?)
}

pub(crate) fn interval_mul(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    interval::scale(call.view(0)?, call.view(1)?.to_double()?, false)
}

pub(crate) fn mul_d_interval(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    interval::scale(call.view(1)?, call.view(0)?.to_double()?, false)
}

pub(crate) fn interval_div(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    interval::scale(call.view(0)?, call.view(1)?.to_double()?, true)
}

pub(crate) fn date_pli(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    shift_date(call.value(0)?, call.value(1)?, false)
}

pub(crate) fn date_mii(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    shift_date(call.value(0)?, call.value(1)?, true)
}

pub(crate) fn integer_pl_date(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    shift_date(call.value(1)?, call.value(0)?, false)
}

pub(crate) fn timestamp_difference(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    apply_timestamp_difference(call.value(0)?, call.value(1)?)
}

fn date_midnight(value: &ScalarValue) -> Result<ScalarValue, Error> {
    let days = value.as_i64()?.ok_or(Error::InvalidTemporal)?;
    Ok(ScalarValue::bigint(
        days.checked_mul(86_400_000_000)
            .ok_or(Error::TemporalFieldOverflow)?,
    ))
}

pub(crate) fn date_pl_interval(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    shift_timestamp(&date_midnight(call.value(0)?)?, call.value(1)?, false, None)
}

pub(crate) fn date_mi_interval(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    shift_timestamp(&date_midnight(call.value(0)?)?, call.value(1)?, true, None)
}

pub(crate) fn interval_pl_date(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    shift_timestamp(&date_midnight(call.value(1)?)?, call.value(0)?, false, None)
}

pub(crate) fn timestamp_pl_interval(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    shift_timestamp(call.value(0)?, call.value(1)?, false, None)
}

pub(crate) fn timestamp_mi_interval(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    shift_timestamp(call.value(0)?, call.value(1)?, true, None)
}

pub(crate) fn interval_pl_timestamp(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    shift_timestamp(call.value(1)?, call.value(0)?, false, None)
}

pub(crate) fn timestamptz_pl_interval(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    shift_timestamp(
        call.value(0)?,
        call.value(1)?,
        false,
        call.context().services.time_zone(),
    )
}

pub(crate) fn timestamptz_mi_interval(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    shift_timestamp(
        call.value(0)?,
        call.value(1)?,
        true,
        call.context().services.time_zone(),
    )
}

pub(crate) fn interval_pl_timestamptz(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    shift_timestamp(
        call.value(1)?,
        call.value(0)?,
        false,
        call.context().services.time_zone(),
    )
}

pub(crate) fn overlaps_tstz(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    let period = |i| -> Result<_, Error> {
        let start = call.value(i)?;
        let duration = call.value(i + 1)?;
        let Some(a) = start.as_i64()? else { return Ok(None) };
        if duration.is_null() { return Ok(Some((a, None))); }
        let b = shift_timestamp(start, duration, false, call.context().services.time_zone())?
            .as_i64()?.ok_or(Error::TypeMismatch)?;
        Ok(Some((a.min(b), Some(a.max(b)))))
    };
    let (Some((a, end_a)), Some((b, end_b))) = (period(0)?, period(2)?) else {
        return Ok(ScalarValue::NULL);
    };
    // A known start strictly inside the other interval determines the
    // result even when the later endpoint is unknown.
    let hit = match a.cmp(&b) {
        std::cmp::Ordering::Less => end_a.map(|end| b < end),
        std::cmp::Ordering::Greater => end_b.map(|end| a < end),
        std::cmp::Ordering::Equal => Some(true),
    };
    Ok(match hit {
        Some(true) if a != b || end_a.is_some() && end_b.is_some() => ScalarValue::boolean(true),
        Some(false) if end_a.is_some() && end_b.is_some() => ScalarValue::boolean(false),
        _ => ScalarValue::NULL,
    })
}
