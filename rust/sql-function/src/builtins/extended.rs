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
use sql_types::{postgres::{timestamp, Array}, Oid};
use values::{ScalarValue, ScalarValueView, Temporal};

pub(super) mod bytea;
pub(crate) use bytea::{bytea_bit, bytea_bit_count, bytea_overlay, bytea_substr, crc32, crc32c, set_byte};
pub mod interval;
pub(crate) use interval::{
    extract_interval, interval_hash, truncate_interval, interval_cmp, interval_mi, interval_pl, interval_um, isfinite_interval, justify_days,
    justify_hours, justify_interval,
};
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

fn shift_date(
    date: &ScalarValue,
    days: &ScalarValue,
    subtract: bool,
) -> Result<ScalarValue, Error> {
    let start = date.as_i64()?.ok_or(Error::TypeMismatch)?;
    if start == i64::from(i32::MIN) || start == i64::from(i32::MAX) {
        return Ok(ScalarValue::bigint(start));
    }
    let n = days.as_i64()?.ok_or(Error::TypeMismatch)?;
    let shifted = if subtract { start - n } else { start + n };
    if i32::try_from(shifted).ok().and_then(sql_types::postgres::Date::from_days).is_none() {
        return Err(Error::Function(Box::new(sql_error::Diagnostic::error(
            sql_error::SqlState::DATETIME_FIELD_OVERFLOW, "date out of range",
        ))));
    }
    Ok(ScalarValue::bigint(shifted))
}

pub(super) fn shift_timestamp(
    timestamp: &ScalarValue,
    delta: &ScalarValue,
    subtract: bool,
    zone: Option<&dyn values::TimestampTimeZone>,
) -> Result<ScalarValue, Error> {
    const DAY: i64 = 86_400_000_000;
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
            return Err(Error::Function(Box::new(sql_error::Diagnostic::error(
                sql_error::SqlState::DATETIME_FIELD_OVERFLOW, "timestamp out of range",
            ))));
        }
        return Ok(ScalarValue::bigint(end));
    }
    if Temporal::timestamp_infinity(utc).is_some() {
        return Ok(ScalarValue::bigint(utc));
    }
    let sign = if subtract { -1i64 } else { 1 };
    let range = || Error::Function(Box::new(sql_error::Diagnostic::error(
        sql_error::SqlState::DATETIME_FIELD_OVERFLOW, "timestamp out of range",
    )));
    let checked = |v: Option<i64>| v.ok_or_else(range);
    // Months and days advance the local calendar separately. Resolve the
    // offset anew after each step so a day can span a DST transition.
    for (months, days) in [(interval.months, 0), (0, interval.days)] {
        if months == 0 && days == 0 {
            continue;
        }
        let offset = zone
            .map(|z| z.offset_at_utc(timestamp::unix_seconds(utc)))
            .transpose()?
            .unwrap_or(0);
        let local = checked(utc.checked_add(i64::from(offset) * 1_000_000))?;
        let next = if months != 0 {
            let date = timestamp::date(local)
                .and_then(|d| d.add_months(sign * i64::from(months)))
                .ok_or_else(range)?;
            let midnight = checked(timestamp::midnight(date))?;
            checked(midnight.checked_add(local.rem_euclid(DAY)))?
        } else {
            // The day displacement alone can exceed i64 even when both endpoints fit.
            let delta = i128::from(sign) * i128::from(days) * i128::from(DAY);
            i64::try_from(i128::from(local) + delta).map_err(|_| range())?
        };
        let offset = zone
            .map(|z| z.offset_at_local(timestamp::unix_seconds(next)))
            .transpose()?
            .unwrap_or(0);
        utc = checked(next.checked_sub(i64::from(offset) * 1_000_000))?;
    }
    let result = checked(utc.checked_add(checked(interval.microseconds.checked_mul(sign))?))?;
    if timestamp::finite(result).is_none() {
        return Err(range());
    }
    Ok(ScalarValue::bigint(result))
}

fn apply_encode(data: &ScalarValue, format: &ScalarValue) -> Result<ScalarValue, Error> {
    use base64::{engine::general_purpose::STANDARD, Engine};
    use std::fmt::Write;
    let bytes = data.as_bytes()?.ok_or(Error::TypeMismatch)?;
    let format = std::str::from_utf8(format.as_bytes()?.ok_or(Error::TypeMismatch)?)
        .map_err(|_| Error::InvalidText)?;
    let mut output = String::new();
    if format.eq_ignore_ascii_case("base32hex") {
        output = bytea::encode_base32hex(bytes);
    } else if format.eq_ignore_ascii_case("base64") {
        // PG wraps every 19 complete groups, including a final full line.
        // Padding on a short final group never introduces a newline.
        for line in bytes.chunks(57) {
            STANDARD.encode_string(line, &mut output);
            if line.len() == 57 {
                output.push('\n');
            }
        }
    } else if format.eq_ignore_ascii_case("base64url") {
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode_string(bytes, &mut output);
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
        return Err(bytea::unknown_encoding(format));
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
            .map_err(|err| super::cast::json_error(raw, err))?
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
        .map_err(|err| super::cast::json_error(raw, err))?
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
    let re = super::regexp::Pattern::compile(pattern, flags).map_err(|mut error| {
        if flags.as_bytes().first().is_some_and(u8::is_ascii_digit) {
            error.hint = Some("If you meant to use regexp_replace() with a start parameter, cast the fourth argument to integer explicitly.".into());
        }
        error
    })?;
    replace_matches(input, &re, replacement, 1, usize::from(!re.global))
}

pub(super) fn replace_matches(
    input: &str, re: &super::regexp::Pattern, replacement: &str, start: usize, occurrence: usize,
) -> Result<String, sql_error::Diagnostic> {
    let mut result = String::new();
    let end = replace_into(input, re, replacement, start, occurrence, |part| match part {
        Piece::Source(begin, end) => result.push_str(&input[begin..end]),
        Piece::Literal(ch) => result.push(ch),
    })?;
    result.push_str(&input[end.unwrap_or(0)..]);
    Ok(result)
}

/// PostgreSQL matches wide characters but copies captures from the
/// original byte ranges. An extension can supply a noncanonical sequence
/// which does not round-trip through Unicode.
pub fn replace_native_text(
    raw: &[u8], pattern: &str, replacement: &str, flags: &str,
) -> Result<ScalarValue, sql_error::Diagnostic> {
    let re = super::regexp::Pattern::compile(pattern, flags)?;
    let mut source = raw;
    let mut text = String::new();
    let mut offsets = vec![0];
    while let Some(&first) = source.first().filter(|&&ch| ch != 0) {
        let width = super::encoding::utf8_width(first);
        let Some((bytes, rest)) = source.split_at_checked(width) else { break };
        let mask = if width == 1 { 0xff } else { 0x7f >> width };
        let number = bytes[1..].iter().fold(u32::from(first & mask), |code, byte| {
            (code << 6) | u32::from(byte & 0x3f)
        });
        text.push(char::from_u32(number).unwrap_or(char::REPLACEMENT_CHARACTER));
        source = rest;
        offsets.resize(text.len() + 1, raw.len() - rest.len());
    }
    let mut result = Vec::new();
    let last = replace_into(&text, &re, replacement, 1, usize::from(!re.global), |part| {
        match part {
            Piece::Source(begin, end) => result.extend_from_slice(&raw[offsets[begin]..offsets[end]]),
            Piece::Literal(ch) => result.extend_from_slice(ch.encode_utf8(&mut [0; 4]).as_bytes()),
        }
    })?;
    if last.is_none_or(|end| end < text.len()) {
        result.extend_from_slice(&raw[offsets[last.unwrap_or(0)]..]);
    }
    Ok(ScalarValue::native_text(result.into()))
}

enum Piece {
    Source(usize, usize),
    Literal(char),
}

fn replace_into(
    input: &str, re: &super::regexp::Pattern, replacement: &str,
    start: usize, occurrence: usize, mut emit: impl FnMut(Piece),
) -> Result<Option<usize>, sql_error::Diagnostic> {
    let mut last = None;
    re.visit(input, start, occurrence, |group| {
        let matched = group.get(0).unwrap();
        emit(Piece::Source(last.unwrap_or(0), matched.start()));
        let mut chars = replacement.chars();
        while let Some(ch) = chars.next() {
            if ch != '\\' {
                emit(Piece::Literal(ch));
                continue;
            }
            match chars.next() {
                Some('&') => emit(Piece::Source(matched.start(), matched.end())),
                Some(n @ '1'..='9') => {
                    if let Some(value) = group.get(n as usize - '0' as usize) {
                        emit(Piece::Source(value.start(), value.end()));
                    }
                }
                Some('\\') | None => emit(Piece::Literal('\\')),
                Some(other) => {
                    emit(Piece::Literal('\\'));
                    emit(Piece::Literal(other));
                }
            }
        }
        last = Some(matched.end());
    })?;
    Ok(last)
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
    result: &sql_types::SqlType,
    item_type: &sql_types::SqlType,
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
    // Named records are already in PostgreSQL output syntax, including
    // quoting of individual fields. Only array-level escaping remains.
    let ty = if result.record_element().is_some() { Oid::TEXT_ARRAY } else { result.oid() };
    let mut array = Array::parse(raw, ty).ok_or(Error::InvalidText)?;
    let element = ty.array_element().ok_or(Error::InvalidProgram)?;
    if array.dimensions.len() > 1 {
        return Err(Error::Function(Box::new(sql_error::Diagnostic::error(
            sql_error::SqlState::DATA_EXCEPTION, "argument must be empty or one-dimensional array",
        ))));
    }
    let lower = array.lower();
    if prepend && lower == i32::MIN {
        return Err(Error::SignedOutOfRange {
            width: sql_types::IntegerWidth::I32,
            value: i128::from(lower) - 1,
        });
    }
    let len = i32::try_from(array.elements.len() + 1).map_err(|_| Error::ProgramLimit)?;
    if lower.checked_add(len).is_none() {
        return Err(Error::Function(Box::new(sql_error::Diagnostic::error(
            sql_error::SqlState::PROGRAM_LIMIT_EXCEEDED, format!("array lower bound is too large: {lower}"),
        ))));
    }
    let value = if item.is_null() {
        None
    } else {
        Some(render(item, element)?)
    };
    if prepend {
        array.elements.insert(0, value);
    } else {
        array.elements.push(value);
    }
    let output = Array::vector(lower, array.elements).to_string();
    if result.oid() == Oid::RECORD_ARRAY && item_type.record_fields().is_some() {
        if let Some(types) = input.record_array_types() {
            let mut layouts = types.to_vec();
            if prepend { layouts.insert(0, item_type.clone()); }
            else { layouts.push(item_type.clone()); }
            return Ok(ScalarValue::record_array(output.into_bytes().into(), layouts));
        }
    }
    Ok(text(output))
}

pub(crate) fn md5(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    Ok(text(format!(
        "{:x}",
        md5::compute(call.value(0)?.as_bytes()?.ok_or(Error::TypeMismatch)?)
    )))
}

pub(crate) fn hash_int4(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    let value = call.value(0)?.as_i64()?.ok_or(Error::TypeMismatch)?;
    let word = i32::try_from(value).map_err(|_| Error::TypeMismatch)?;
    Ok(ScalarValue::integer(sql_types::postgres::hash_int4(word)))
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
    Ok(ScalarValue::bigint(micros - timestamp::UNIX_OFFSET))
}

pub(crate) fn random_uuid(_call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    let id = uuid_generator::generate_v4().map_err(|_| Error::RandomSourceUnavailable)?;
    Ok(ScalarValue::from_bytes(
        &sql_types::Oid::UUID.sql_type(),
        id.as_bytes(),
    )?)
}

pub(crate) fn json_object(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    use sql_error::{Diagnostic, SqlState};

    let array = |i| Array::parse(json_input(call.value(i)?)?, Oid::TEXT_ARRAY).ok_or(Error::InvalidText);
    let dimensions = |message| Error::Function(Box::new(Diagnostic::error(SqlState::ARRAY_SUBSCRIPT_ERROR, message)));
    let keys = array(0)?;
    let mut out = String::from("{");
    let mut append = |key: &Option<String>, value: &Option<String>| -> Result<(), Error> {
        let key = key.as_deref().ok_or_else(|| Error::Function(Box::new(Diagnostic::error(
            SqlState::NULL_VALUE_NOT_ALLOWED, "null value not allowed for object key",
        ))))?;
        if out.len() > 1 { out.push_str(", "); }
        json::postgres::quoted(key, &mut out).map_err(|_| Error::InvalidText)?;
        out.push_str(" : ");
        if let Some(value) = value {
            json::postgres::quoted(value, &mut out).map_err(|_| Error::InvalidText)?;
        } else {
            out.push_str("null");
        }
        Ok(())
    };
    if call.arguments().len() == 2 {
        let values = array(1)?;
        if keys.dimensions.len() > 1 || keys.dimensions.len() != values.dimensions.len() {
            return Err(dimensions("wrong number of array subscripts"));
        }
        if keys.elements.len() != values.elements.len() {
            return Err(dimensions("mismatched array dimensions"));
        }
        for (key, value) in keys.elements.iter().zip(&values.elements) { append(key, value)?; }
    } else {
        match keys.dimensions.as_slice() {
            [_] if !keys.elements.len().is_multiple_of(2) =>
                return Err(dimensions("array must have even number of elements")),
            [_, width] if width.len != 2 => return Err(dimensions("array must have two columns")),
            [] | [_] | [_, _] => {}
            _ => return Err(dimensions("wrong number of array subscripts")),
        }
        for pair in keys.elements.chunks_exact(2) { append(&pair[0], &pair[1])?; }
    }
    out.push('}');
    if call.return_type().oid() == Oid::JSONB {
        out = json::postgres::normalize(&out).map_err(|_| Error::InvalidText)?;
    }
    Ok(text(out))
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

pub(crate) fn column_toast_chunk_id(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    Ok(call.value(0)?.toast_chunk_id().map_or(ScalarValue::NULL, |id| ScalarValue::bigint(i64::from(id))))
}

pub(crate) fn column_compression(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    if call.value(0)?.is_pglz() { call.text_result("pglz") } else { Ok(ScalarValue::NULL) }
}

pub(crate) fn column_size(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    let value = call.value(0)?;
    if let Some(bytes) = value.stored_size() {
        return Ok(ScalarValue::integer(bytes.try_into().map_err(|_| Error::IntegerDomainOutOfRange)?));
    }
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

pub(crate) fn json_strip_nulls(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    let input = json_input(call.value(0)?)?;
    let arrays = call.value(1)?.as_i64()? == Some(1);
    json::postgres::strip_text_nulls(input, arrays)
        .map(text)
        .map_err(|e| super::cast::json_error(input, e))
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
    if call.arguments().len() == 3 {
        let zone = time_zone::named_zone(&call.text(2)?)?;
        return time_zone::truncate(call.value(0)?, call.value(1)?, Some(&zone));
    }
    time_zone::truncate(
        call.value(0)?,
        call.value(1)?,
        call.context().services.time_zone(),
    )
}

pub(crate) fn epoch_timestamp(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    use sql_types::postgres::timestamp;
    let seconds = call.view(0)?.to_double()?;
    let overflow = |message: String| Error::Function(Box::new(sql_error::Diagnostic::error(
        sql_error::SqlState::DATETIME_FIELD_OVERFLOW, message,
    )));
    if seconds.is_nan() {
        return Err(overflow("timestamp cannot be NaN".into()));
    }
    let value = if seconds.is_infinite() {
        if seconds.is_sign_positive() { i64::MAX } else { i64::MIN }
    } else {
        let micros = (seconds - (timestamp::UNIX_OFFSET / 1_000_000) as f64) * 1_000_000.;
        timestamp::finite(micros.round_ties_even() as i64)
            .ok_or_else(|| overflow(format!(r#"timestamp out of range: "{seconds}""#)))?
    };
    Ok(ScalarValue::bigint(value))
}

pub(crate) fn timezone_local(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    time_zone::convert(call.value(0)?, call.value(1)?, true)
}

pub(crate) fn timezone_utc(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    time_zone::convert(call.value(0)?, call.value(1)?, false)
}

pub(crate) fn array_append(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    array_push(
        call.return_type(),
        call.argument_type(1)?,
        false,
        call.value(0)?,
        call.value(1)?,
    )
}

pub(crate) fn array_prepend(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    array_push(
        call.return_type(),
        call.argument_type(0)?,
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

fn json_path(call: &FunctionCall<'_>, as_text: bool) -> Result<ScalarValue, Error> {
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
        .map_err(|err| super::cast::json_error(&document, err))?
        .map_or(ScalarValue::NULL, text))
}

pub(crate) fn json_extract_path(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    json_path(call, false)
}

pub(crate) fn json_extract_path_text(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    json_path(call, true)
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

pub(crate) fn jsonb_cmp(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    json::postgres::compare(&call.text(0)?, &call.text(1)?)
        .map(|order| ScalarValue::bigint(order as i64))
        .map_err(|_| Error::InvalidText)
}

pub(crate) fn jsonb_pretty(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    // JSONB input is normalized. Keep key order, numeric scales and string
    // escapes verbatim, changing only whitespace at container boundaries.
    let input = json_input(call.value(0)?)?;
    let mut output = String::with_capacity(input.len());
    let mut depth = 0usize;
    let mut quoted = false;
    let mut escaped = false;
    let mut newline = false;
    for ch in input.chars() {
        if quoted {
            output.push(ch);
            if !escaped && ch == '"' {
                quoted = false;
            }
            escaped = !escaped && ch == '\\';
            continue;
        }
        if matches!(ch, ']' | '}') {
            depth = depth.checked_sub(1).ok_or(Error::InvalidText)?;
            newline = true;
        }
        if newline {
            if ch == ' ' {
                continue;
            }
            output.push('\n');
            output.extend(std::iter::repeat_n(' ', depth * 4));
        }
        quoted = ch == '"';
        newline = matches!(ch, '[' | '{' | ',');
        depth += usize::from(matches!(ch, '[' | '{'));
        output.push(ch);
    }
    Ok(text(output))
}

pub(crate) fn jsonb_concat(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    apply_jsonb_concat(call.value(0)?, call.value(1)?)
}

pub(crate) fn jsonb_path_operator(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    let exists = call.info.description.function_oid == sql_types::postgres::builtins::procedure::JSONB_PATH_EXISTS_OPR;
    let document = json_input(call.value(0)?)?;
    let path = json_input(call.value(1)?)?;
    use json::postgres::jsonpath::{evaluate, EvaluationError};
    let control = call.context().control;
    // Keep the bounded, streaming evaluator for simple indexable paths.
    // Computed accessors and predicates use the full SQL/JSON evaluator.
    let evaluated = evaluate(document, path, exists, control.memory_budget_bytes(), || control.check());
    if matches!(evaluated, Err(EvaluationError::InvalidPath)) {
        return super::jsonpath::jsonb_path(call);
    }
    evaluated.map(|value| value.map_or(ScalarValue::NULL, ScalarValue::boolean))
        .map_err(|error| match error {
            EvaluationError::InvalidPath => Error::InvalidText,
            EvaluationError::Input(error) => super::cast::json_error(document, error),
            EvaluationError::MemoryLimit => Error::Function(Box::new(sql_error::Diagnostic::error(
                sql_error::SqlState::OUT_OF_MEMORY, "query memory limit exceeded",
            ))),
            EvaluationError::Interrupted(error) => error,
        })
}

pub(crate) fn jsonb_contains(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    apply_jsonb_contains(call.value(0)?, call.value(1)?)
}

pub(crate) fn jsonb_contained(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    apply_jsonb_contains(call.value(1)?, call.value(0)?)
}

fn key_array(call: &FunctionCall<'_>) -> Result<Array, Error> {
    Array::parse(json_input(call.value(1)?)?, Oid::TEXT_ARRAY).ok_or(Error::InvalidText)
}

fn jsonb_exists_keys(call: &FunctionCall<'_>, all: bool) -> Result<ScalarValue, Error> {
    let input = json_input(call.value(0)?)?;
    let keys = key_array(call)?;
    let mut names = std::collections::HashSet::<String>::new();
    match input.as_bytes().first() {
        Some(b'{') => {
            let entries = json::postgres::object_entries(input, json::postgres::ObjectOutput::Keys)
                .map_err(|_| Error::InvalidText)?;
            names.extend(entries.into_iter().map(|(key,_)| key));
        }
        Some(b'[') => {
            for raw in json::postgres::array_elements(input).map_err(|_| Error::InvalidText)? {
                if raw.starts_with('"') {
                    names.insert(serde_json::from_str(raw).map_err(|_| Error::InvalidText)?);
                }
            }
        }
        Some(b'"') => { names.insert(serde_json::from_str(input).map_err(|_| Error::InvalidText)?); }
        _ => {}
    }
    for key in keys.elements.iter().flatten() {
        if names.contains(key) != all { return Ok(ScalarValue::boolean(!all)); }
    }
    Ok(ScalarValue::boolean(all))
}

pub(crate) fn jsonb_exists_any(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    jsonb_exists_keys(call, false)
}

pub(crate) fn jsonb_exists_all(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    jsonb_exists_keys(call, true)
}

pub(crate) fn jsonb_delete_keys(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    let input = json_input(call.value(0)?)?;
    let array;
    let keys = if call.arguments().len() == 2 && call.argument_type(1)?.oid() == Oid::TEXT_ARRAY {
        array = key_array(call)?;
        array.elements.iter().filter_map(Option::as_deref).collect::<Vec<_>>()
    } else {
        call.arguments()[1..].iter().filter(|v| !v.is_null()).map(json_input).collect::<Result<Vec<_>, _>>()?
    };
    json::postgres::delete_keys(input, &keys).map(text).map_err(|err| match err {
        json::postgres::MutationError::Scalar => Error::Function(Box::new(sql_error::Diagnostic::error(
            sql_error::SqlState::INVALID_PARAMETER_VALUE, "cannot delete from scalar"))),
        _ => Error::InvalidText,
    })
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

pub(super) fn date_midnight(value: &ScalarValue) -> Result<ScalarValue, Error> {
    let days = value.as_i64()?.ok_or(Error::InvalidTemporal)?;
    super::clock::convert_calendar(days, Oid::DATE, &Oid::TIMESTAMP.sql_type(), None)
        .map(ScalarValue::bigint)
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
    shift_zoned(call, false)
}

pub(crate) fn timestamptz_mi_interval(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    shift_zoned(call, true)
}

fn shift_zoned(call: &FunctionCall<'_>, subtract: bool) -> Result<ScalarValue, Error> {
    if call.arguments().len() == 3 {
        let zone = time_zone::named_zone(&call.text(2)?)?;
        shift_timestamp(call.value(0)?, call.value(1)?, subtract, Some(&zone))
    } else {
        shift_timestamp(call.value(0)?, call.value(1)?, subtract, call.context().services.time_zone())
    }
}

pub(crate) fn interval_pl_timestamptz(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    shift_timestamp(
        call.value(1)?,
        call.value(0)?,
        false,
        call.context().services.time_zone(),
    )
}

pub(crate) fn combine_datetime(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    let d = usize::from(call.argument_type(0)?.oid() != Oid::DATE);
    let midnight = date_midnight(call.value(d)?)?.as_i64()?.ok_or(Error::TypeMismatch)?;
    if Temporal::timestamp_infinity(midnight).is_some() {
        return Ok(ScalarValue::bigint(midnight));
    }
    let time = super::clock::clock_at(call, 1 - d)?;
    let local = midnight.checked_add(time.utc_micros()).ok_or(Error::TemporalFieldOverflow)?;
    // TIMETZ already supplied an offset. A plain clock needs the session
    // offset at this local date only when the result is zoned.
    let zone = call.context().services.time_zone().filter(|_| time.east.is_none());
    super::clock::convert_calendar(local, Oid::TIMESTAMP, call.return_type(), zone)
        .map(ScalarValue::bigint)
}

pub(crate) fn overlaps(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    let ty = call.argument_type(0)?.oid();
    let clock = matches!(ty, Oid::TIME | Oid::TIME_WITH_TIME_ZONE);
    let zone = call.context().services.time_zone().filter(|_| ty == Oid::TIMESTAMPTZ);
    let endpoint = |i| -> Result<_, Error> {
        if call.value(i)?.is_null() {
            Ok(None)
        } else if clock {
            Ok(Some(super::clock::clock_at(call, i)?.order_key()))
        } else {
            Ok(call.value(i)?.as_i64()?.map(|value| (value, 0)))
        }
    };
    let period = |i| -> Result<_, Error> {
        let first = endpoint(i)?;
        let last = if call.argument_type(i + 1)?.oid() != Oid::INTERVAL {
            endpoint(i + 1)?
        } else if first.is_none() || call.value(i + 1)?.is_null() {
            None
        } else if clock {
            let mut time = super::clock::clock_at(call, i)?;
            let delta = super::clock::finite_clock_shift(
                &call.text(i + 1)?, "cannot add infinite interval to time",
            )?;
            time.micros = (time.micros + delta).rem_euclid(timestamp::DAY);
            Some(time.order_key())
        } else {
            shift_timestamp(call.value(i)?, call.value(i + 1)?, false, zone)?
                .as_i64()?.map(|value| (value, 0))
        };
        Ok(match (first, last) {
            (Some(a), Some(b)) => Some((a.min(b), Some(a.max(b)))),
            (Some(a), None) | (None, Some(a)) => Some((a, None)),
            (None, None) => None,
        })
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
