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

//! Built-in instructions selected at bind time. No catalog access on a row.

pub(super) mod bytea;

use super::{cast_integer, Error, OverflowPolicy, ScalarValue, ScalarValueView};
use charset::TextCollation;
use sql_types::{postgres::Array, Oid};

pub fn render(value: &ScalarValue, source: Oid) -> Result<String, Error> {
    Ok(sql_function::conversion::postgres_text(value, source)?)
}

pub fn input(value: String, target: Oid, modifier: i32) -> Result<ScalarValue, Error> {
    Ok(sql_function::conversion::postgres_input(
        value, target, modifier,
    )?)
}

pub(super) fn text(value: String) -> ScalarValue {
    ScalarValue::text(value.into_bytes().into(), TextCollation::C).expect("Rust strings are UTF-8")
}

fn decimal_type(precision: u8, scale: u8) -> Result<SqlType, Error> {
    SqlType::decimal(precision, scale).map_err(|_| Error::Decimal(DecimalError::OutOfRange))
}

use sql_types::postgres::Array;
use values::{DateRepresentation, FractionalSecondsMode, Temporal};

pub fn render(value: &ScalarValue, source: Oid) -> Result<String, Error> {
    render_view(value.view(&source.sql_type())?, source)
}

/// PostgreSQL output functions differ from explicit text casts for booleans.
pub fn type_output(value: &ScalarValue, source: Oid) -> Result<String, Error> {
    if source == Oid::BOOL {
        return Ok(if value.as_i64()? == Some(0) { "f" } else { "t" }.into());
    }
    render(value, source)
}

pub fn diagnostic_value(value: &ScalarValue, source: Oid) -> Result<String, Error> {
    if value.is_null() {
        return Ok("null".into());
    }
    let mut result = type_output(value, source)?;
    if result.len() > 64 {
        result.truncate(result.floor_char_boundary(64));
        result.push_str("...");
    }
    Ok(result)
}

pub fn input(value: String, target: Oid, modifier: i32) -> Result<ScalarValue, Error> {
    let result =
        SqlType::from_catalog(target, modifier, target.default_collation()).ok_or(Error::InvalidText)?;
    convert(text(value), &Oid::TEXT.sql_type(), Oid::UNKNOWN, &result, None)
}
fn render_view(value: ScalarValueView<'_>, source: Oid) -> Result<String, Error> {
    Ok(match value {
        ScalarValueView::Signed { value: n, .. } if source == Oid::MONEY => {
            sql_types::postgres::Money(n).to_string()
        }
        ScalarValueView::Signed { value: n, .. } if source == Oid::XID8 => (n as u64).to_string(),
        ScalarValueView::Signed { value: n, .. } if source == Oid::TID => {
            sql_types::postgres::TupleId::unpack(n).ok_or(Error::InvalidText)?.to_string()
        }
        ScalarValueView::Signed { value: n, .. } if source == Oid::DATE => {
            Temporal::Date(n.try_into().ok()).iso_text().ok_or(Error::InvalidTemporal)?
        }
        ScalarValueView::Signed { value: n, .. } if matches!(source, Oid::TIMESTAMP | Oid::TIMESTAMPTZ) => {
            if let Some(text) = Temporal::timestamp_infinity(n) {
                return Ok(text.to_owned());
            }
            Temporal::DateTime(Some(n)).iso_text().ok_or(Error::InvalidTemporal)?
        }
        ScalarValueView::Signed { value: n, .. } if source == Oid::REGPROC => {
            sql_types::postgres::routines::procedure_label(Oid(n as u32)).into_owned()
        }
        ScalarValueView::Signed { value: 0, .. } if source == Oid::REGTYPE => "-".into(),
        ScalarValueView::Signed { value: n, .. } if source == Oid::REGTYPE => {
            Oid(n as u32).as_builtin().map_or_else(|| n.to_string(), |ty| ty.display_name().into())
        }
        ScalarValueView::Signed { value: n, .. } if source == Oid::BOOL => (n != 0).to_string(),
        ScalarValueView::Signed { value: n, .. } => n.to_string(),
        ScalarValueView::Float32 { value: n, .. } => n.to_string(),
        ScalarValueView::Float64 { value: n, .. } => n.to_string(),
        ScalarValueView::Decimal { value: n, .. } => n.to_sql_text(),
        ScalarValueView::Text { bytes, .. } => {
            std::str::from_utf8(bytes).map_err(|_| Error::InvalidText)?.into()
        }
        value @ ScalarValueView::NamedEnum { .. } => value.named_enum_label()?.to_owned(),
        ScalarValueView::Binary { bytes, .. } if source == Oid::UUID => {
            sql_types::postgres::Uuid::from_slice(bytes).map_err(|_| Error::TypeMismatch)?.to_string()
        }
        ScalarValueView::Binary { bytes, .. } => {
            use std::fmt::Write;
            let mut s = String::from("\\x");
            for b in bytes.iter() {
                write!(s, "{b:02x}").unwrap();
            }
            s
        }
        _ => return Err(Error::TypeMismatch),
    })
}

fn boolean(value: ScalarValueView<'_>) -> Result<ScalarValue, Error> {
    let flag = match value {
        ScalarValueView::Signed { value: n, .. } => n != 0,
        ScalarValueView::Text { bytes, .. } => {
            let s = std::str::from_utf8(bytes).map_err(|_| Error::InvalidText)?;
            sql_types::postgres::parse_boolean(s).ok_or(Error::InvalidText)?
        }
        _ => return Err(Error::TypeMismatch),
    };
    Ok(ScalarValue::boolean(flag))
}

// An abbreviated clock is HH:MM, or MM:SS.fraction if the
// second field has a decimal point. pg_interval expects HH:MM:SS.
fn expand_interval_clock(input: &str) -> Result<String, Error> {
    let field = input.split_ascii_whitespace().find(|v| v.contains(':')).ok_or(Error::InvalidTemporal)?;
    let (first, second) = field.split_once(':').ok_or(Error::InvalidTemporal)?;
    let head = first.strip_prefix(['-', '+']).unwrap_or(first);
    let sign = &first[..first.len() - head.len()];
    let digits = |v: &str| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit());
    if !digits(head) { return Err(Error::InvalidTemporal); }
    let clock = if let Some((sec, fraction)) = second.split_once('.') {
        if !digits(sec) || !digits(fraction) { return Err(Error::InvalidTemporal); }
        let minutes = head.parse::<u32>().map_err(|_| interval_overflow())?;
        if minutes >= 60 || sec.parse::<u32>().map_err(|_| interval_overflow())? > 60 {
            return Err(interval_overflow());
        }
        format!("{sign}00:{head}:{second}")
    } else {
        if !digits(second) { return Err(Error::InvalidTemporal); }
        if second.parse::<u32>().map_err(|_| interval_overflow())? >= 60 {
            return Err(interval_overflow());
        }
        format!("{field}:00")
    };
    Ok(input.replacen(field, &clock, 1))
}

fn parse_interval(input: &str) -> Result<pg_interval::Interval, Error> {
    use pg_interval::Interval;
    if input.starts_with('P') {
        return Interval::from_iso(input).map_err(|_| Error::InvalidTemporal);
    }
    if input.starts_with('@') {
        return Interval::from_postgres_verbose(input).map_err(|_| Error::InvalidTemporal);
    }

    let expanded = if input.matches(':').count() == 1 {
        Some(expand_interval_clock(input)?)
    } else {
        None
    };
    let input = expanded.as_deref().unwrap_or(input);
    if !input.contains(['m', 'M', 'u', 'U', 's', 'S', 'h', 'H']) {
        return crate::interval::parse(input);
    }

    // pg_interval lacks subsecond units. Keep those fields in integer
    // microseconds and let it parse the remaining calendar and clock fields.
    let mut fields: Vec<&str> = Vec::new();
    let (mut millis, mut micros) = (None, None);
    let mut clock = false;
    for token in input.split_ascii_whitespace() {
        let offset = token.find(|ch: char| ch.is_ascii_alphabetic()).unwrap_or(token.len());
        let (number, unit) = token.split_at(offset);
        let (slot, scale) = match unit.to_ascii_lowercase().as_str() {
            "ms" | "msec" | "msecs" | "msecond" | "mseconds" | "millisecond" | "milliseconds" => (&mut millis, 1000),
            "us" | "usec" | "usecs" | "usecond" | "useconds" | "microsecond" | "microseconds" => (&mut micros, 1),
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
                    clock |= value.split_once('.').is_some_and(|(_, f)| f.bytes().any(|b| b != b'0'));
                }
                fields.push(canonical);
                continue;
            }
        };
        if slot.is_some() {
            return Err(Error::InvalidTemporal);
        }
        let value = if number.is_empty() { fields.pop().ok_or(Error::InvalidTemporal)? } else { number };
        *slot = Some(subsecond_micros(value, scale)?);
    }
    if clock && (millis.is_some() || micros.is_some()) {
        return Err(Error::InvalidTemporal);
    }
    let mut interval = if fields.is_empty() {
        Interval::new(0, 0, 0)
    } else {
        Interval::from_postgres(&fields.join(" ")).map_err(|_| Error::InvalidTemporal)?
    };
    interval.microseconds = interval.microseconds.checked_add(millis.unwrap_or(0))
        .and_then(|n| n.checked_add(micros.unwrap_or(0))).ok_or_else(interval_overflow)?;
    Ok(interval)
}

fn interval_overflow() -> Error {
    Error::Function(Box::new(sql_error::Diagnostic::error(
        sql_error::SqlState::INTERVAL_FIELD_OVERFLOW, "interval field value out of range",
    )))
}

fn subsecond_micros(value: &str, scale: i64) -> Result<i64, Error> {
    let (whole, fraction) = value.split_once('.').unwrap_or((value, ""));
    let whole = if whole.is_empty() && value.starts_with('.') {
        0
    } else {
        whole.parse::<i64>().map_err(|e| match e.kind() {
            std::num::IntErrorKind::PosOverflow | std::num::IntErrorKind::NegOverflow => interval_overflow(),
            _ => Error::InvalidTemporal,
        })?
    };
    if !fraction.bytes().all(|b| b.is_ascii_digit()) {
        return Err(Error::InvalidTemporal);
    }
    let mut micros = whole.checked_mul(scale).ok_or_else(interval_overflow)?;
    if !fraction.is_empty() {
        // PostgreSQL rounds exact half-microseconds toward zero here.
        let decimal = &value[value.len() - fraction.len() - 1..];
        let scaled = decimal.parse::<f64>().map_err(|_| Error::InvalidTemporal)? * scale as f64;
        let part = scaled as i64 + i64::from(scaled.fract() > 0.5);
        micros = micros.checked_add(if value.starts_with('-') { -part } else { part })
            .ok_or_else(interval_overflow)?;
    }
    Ok(micros)
}

fn convert(
    value: ScalarValue,
    source_type: &SqlType,
    source: Oid,
    result: &SqlType,
    zone: Option<&dyn values::TimestampTimeZone>,
) -> Result<ScalarValue, Error> {
    let target = result.builtin().ok_or(Error::InvalidProgram)?;
    let view = value.view(source_type)?;
    match target {
        Oid::UUID if source == Oid::UUID => Ok(value),
        Oid::UUID => {
            let id = sql_types::postgres::parse_uuid(view.as_bytes()?.ok_or(Error::InvalidText)?)
                .ok_or(Error::InvalidText)?;
            Ok(ScalarValue::from_bytes(result, id.as_bytes())?)
        }
        Oid::INET | Oid::CIDR => {
            let network =
                sql_types::postgres::Network::parse(&render_view(view, source)?, target == Oid::CIDR)
                    .ok_or(Error::InvalidText)?;
            Ok(text(network.to_string()))
        }
        Oid::LSEG | Oid::BOX | Oid::PATH | Oid::POLYGON => {
            let geometry = sql_types::postgres::Geometry::parse(&render_view(view, source)?, target)
                .map_err(|err| match err {
                    sql_types::postgres::PointError::Syntax => Error::InvalidText,
                    sql_types::postgres::PointError::Range => Error::FloatOutOfRange,
                })?;
            Ok(text(geometry.to_string()))
        }
        Oid::INTERVAL => {
            let input = render_view(view, source)?;
            let input = input.trim();
            if input.is_empty() {
                return Err(Error::InvalidTemporal);
            }
            let interval = parse_interval(input)?;
            Ok(text(crate::interval::render(interval)))
        }
        Oid::PG_SNAPSHOT => {
            let snapshot = sql_types::postgres::PgSnapshot::parse(&render_view(view, source)?)
                .ok_or(Error::InvalidText)?;
            Ok(text(snapshot.to_string()))
        }
        Oid::POINT => {
            let point =
                sql_types::postgres::Point::parse(&render_view(view, source)?).map_err(|e| match e {
                    sql_types::postgres::PointError::Syntax => Error::InvalidText,
                    sql_types::postgres::PointError::Range => Error::FloatOutOfRange,
                })?;
            Ok(text(point.to_string()))
        }
        Oid::MONEY => {
            if let ScalarValueView::Signed { value: n, .. } = view {
                return if source == Oid::MONEY {
                    Ok(value)
                } else {
                    n.checked_mul(100).map(ScalarValue::bigint).ok_or(Error::IntegerDomainOutOfRange)
                };
            }
            let input = render_view(view, source)?;
            sql_types::postgres::Money::parse(&input)
                .map(|n| ScalarValue::bigint(n.0))
                .ok_or(Error::InvalidText)
        }
        Oid::TID => {
            let id =
                sql_types::postgres::TupleId::parse(&render_view(view, source)?).ok_or(Error::InvalidText)?;
            Ok(ScalarValue::bigint(id.packed()))
        }
        Oid::XID if source == Oid::XID8 => match view {
            ScalarValueView::Signed { value: n, .. } => Ok(ScalarValue::bigint(i64::from(n as u32))),
            _ => Err(Error::TypeMismatch),
        },
        Oid::INT2_ARRAY | Oid::INT4_ARRAY | Oid::INT8_ARRAY
            if matches!(source, Oid::TEXT_ARRAY | Oid::INT2_ARRAY | Oid::INT4_ARRAY | Oid::INT8_ARRAY) => {
            let width = target.array_element().and_then(|ty| ty.sql_type().integer_width())
                .ok_or(Error::TypeMismatch)?;
            let input = std::str::from_utf8(view.as_bytes()?.ok_or(Error::TypeMismatch)?)
                .map_err(|_| Error::InvalidText)?;
            let mut array = Array::parse(input, source).ok_or(Error::InvalidText)?;
            let ty = Oid::TEXT.sql_type();
            for item in array.elements.iter_mut().flatten() {
                let value = ScalarValueView::try_bytes(&ty, item.as_bytes())?;
                let integer = cast_integer(width, value, OverflowPolicy::Error)?;
                *item = integer.as_i64()?.ok_or(Error::TypeMismatch)?.to_string();
            }
            Ok(text(array.to_string()))
        }
        Oid::INT2_VECTOR
        | Oid::OID_VECTOR
        | Oid::FLOAT4_ARRAY
        | Oid::FLOAT8_ARRAY
        | Oid::INT4_ARRAY
        | Oid::INT8_ARRAY
        | Oid::TID_ARRAY
        | Oid::UUID_ARRAY
        | Oid::CHAR_ARRAY
        | Oid::INT2_ARRAY
        | Oid::OID_ARRAY
        | Oid::TEXT_ARRAY => {
            let input = render_view(view, source)?;
            let ty = if source == Oid::INT2_VECTOR && target == Oid::INT2_ARRAY { source } else { target };
            let array = Array::parse(&input, ty).ok_or(Error::InvalidText)?;
            if matches!(target, Oid::INT2_VECTOR | Oid::OID_VECTOR) {
                Ok(text(array.elements.into_iter().flatten().collect::<Vec<_>>().join(" ")))
            } else {
                Ok(text(array.to_string()))
            }
        }
        Oid::ACLITEM => render_view(view, source)?.parse::<sql_types::postgres::acl::AclItem>()
            .map(|item| text(item.to_string()))
            .map_err(|message| Error::Function(Box::new(sql_error::Diagnostic::error(
                sql_error::SqlState::INVALID_TEXT_REPRESENTATION, message)))),
        Oid::JSONB if source == Oid::JSONB => Ok(value),
        Oid::JSONB => {
            use json::postgres::Error as JsonError;
            use sql_error::SqlState;
            let raw = render_view(view, source)?;
            let normalized = json::postgres::normalize(&raw).map_err(|err| {
                let (state, reason) = match err {
                    JsonError::Syntax => (SqlState::INVALID_TEXT_REPRESENTATION, "invalid input syntax for type json"),
                    JsonError::NumberRange => (SqlState::NUMERIC_VALUE_OUT_OF_RANGE, "value overflows numeric format"),
                    JsonError::NullCharacter => (SqlState::UNTRANSLATABLE_CHARACTER, "unsupported Unicode escape sequence"),
                    JsonError::Depth => (SqlState::PROGRAM_LIMIT_EXCEEDED, "jsonb nesting limit exceeded"),
                };
                Error::Function(Box::new(sql_error::Diagnostic::error(state, reason)))
            })?;
            Ok(text(normalized))
        }
        Oid::JSON => {
            let raw = render_view(view, source)?;
            json::postgres::validate(&raw).map_err(|_| Error::InvalidText)?;
            // PostgreSQL json retains the original whitespace and duplicate keys.
            Ok(text(raw))
        }
        Oid::DATE | Oid::TIMESTAMP | Oid::TIMESTAMPTZ => {
            if target == source && result.typmod() == source_type.typmod() {
                return Ok(value);
            }
            if matches!(source, Oid::TIMESTAMP | Oid::TIMESTAMPTZ) && target != Oid::DATE
                && value.as_i64()?.and_then(Temporal::timestamp_infinity).is_some()
            {
                return Ok(value);
            }
            let mut literal = if source == Oid::TIMESTAMPTZ && target != source {
                let micros = value.as_i64()?.ok_or(Error::InvalidTemporal)?;
                let offset = zone
                    .map(|z| z.offset_at_utc(micros.div_euclid(1_000_000)))
                    .transpose()?
                    .unwrap_or(0);
                let local = micros
                    .checked_add(i64::from(offset) * 1_000_000)
                    .ok_or(Error::TemporalFieldOverflow)?;
                Temporal::DateTime(Some(local))
                    .iso_text()
                    .ok_or(Error::InvalidTemporal)?
            } else {
                render_view(view, source)?
            };
            if target != Oid::DATE {
                if let Some(n) = Temporal::parse_timestamp_infinity(literal.as_bytes()) {
                    return Ok(ScalarValue::bigint(n));
                }
            }
            if literal.trim().eq_ignore_ascii_case("epoch") {
                return Ok(ScalarValue::bigint(0));
            }
            // PG accepts single-digit month/day fields. Normalize at the
            // SQL boundary so storage still consumes canonical literals.
            if (8..10).contains(&literal.len()) {
                let mut fields = literal.split('-');
                if let (Some(y), Some(m), Some(d), None) =
                    (fields.next(), fields.next(), fields.next(), fields.next())
                {
                    if y.len() == 4 && (1..=2).contains(&m.len()) && (1..=2).contains(&d.len())
                        && [y, m, d].iter().all(|v| v.bytes().all(|b| b.is_ascii_digit()))
                    {
                        literal = format!("{y}-{m:0>2}-{d:0>2}");
                    }
                }
            }
            let ty = if target == Oid::DATE {
                if matches!(source, Oid::TIMESTAMP | Oid::TIMESTAMPTZ) {
                    literal.truncate(10);
                }
                sql_types::TemporalType::Date
            } else {
                if literal.len() == 10 {
                    literal.push_str(" 00:00:00");
                } else if target == Oid::TIMESTAMP && literal.len() == 16 {
                    literal.push_str(":00");
                }
                let precision =
                    sql_types::FractionalSecondsPrecision::new(result.typmod().try_into().unwrap_or(6))
                        .ok_or(Error::InvalidTemporal)?;
                if target == Oid::TIMESTAMPTZ {
                    let zone = if source == Oid::TIMESTAMPTZ { None } else { zone };
                    return Temporal::parse_timestamptz(literal.as_bytes(), precision, zone)
                        .map(ScalarValue::bigint).ok_or(Error::InvalidTemporal);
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
                _ if literal.as_bytes().get(4) == Some(&b'-') && literal.as_bytes().get(7) == Some(&b'-') => {
                    Err(Error::TemporalFieldOverflow)
                }
                _ => Err(Error::InvalidTemporal),
            }
        }
        Oid::BOOL => boolean(view),
        Oid::XID8 if matches!(view, ScalarValueView::Text { .. }) => {
            let xid = render_view(view, source)?.trim().parse::<u64>().map_err(|_| Error::InvalidText)?;
            Ok(ScalarValue::bigint(xid as i64))
        }
        Oid::INT2 | Oid::INT4 | Oid::INT8 | Oid::XID8 => {
            let integer = result.integer_width().ok_or(Error::InvalidProgram)?;
            let bigint = Oid::INT8.sql_type();
            let v = match view {
                ScalarValueView::Binary { bytes, .. } => {
                    if bytes.len() > target.len_bytes() as usize {
                        return Err(Error::IntegerDomainOutOfRange);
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
                            | Oid::REGPROC | Oid::REGPROCEDURE | Oid::REGOPERATOR
                            | Oid::REGTYPE
                            | Oid::REGCLASS
                            | Oid::REGNAMESPACE
                            | Oid::XID
                            | Oid::CID
                    ) && target == Oid::INT4 =>
                {
                    ScalarValueView::signed_with_type(&bigint, n as i32 as i64)?
                }
                ScalarValueView::Text { bytes: s, .. } if source == Oid::CHAR => {
                    let signed = i64::from(s.first().copied().unwrap_or(0) as i8);
                    ScalarValueView::signed_with_type(&bigint, signed)?
                }
                ScalarValueView::Float32 { value: n, .. } => ScalarValueView::float32(n.round_ties_even()),
                ScalarValueView::Float64 { value: n, .. } => ScalarValueView::float64(n.round_ties_even()),
                _ => view,
            };
            cast_integer(integer, v, OverflowPolicy::Error)
        }
        Oid::OID | Oid::REGPROC | Oid::REGPROCEDURE | Oid::REGOPERATOR | Oid::REGTYPE | Oid::REGCLASS | Oid::REGNAMESPACE | Oid::XID | Oid::CID => {
            if let ScalarValueView::Signed { value: n, .. } = view {
                if !(i64::from(i32::MIN)..=i64::from(u32::MAX)).contains(&n) {
                    return Err(Error::IntegerDomainOutOfRange);
                }
                return Ok(ScalarValue::bigint(i64::from(n as u32)));
            }
            if target == Oid::REGTYPE {
                let name = render_view(view, source)?;
                if let Some(ty) =
                    Oid::BUILTINS.iter().find(|ty| ty.name() == name || ty.display_name() == name)
                {
                    return Ok(ScalarValue::bigint((*ty).into()));
                }
            }
            let n = render_view(view, source)?.trim().parse::<i64>().map_err(|_| Error::InvalidText)?;
            if !(i64::from(i32::MIN)..=i64::from(u32::MAX)).contains(&n) {
                return Err(Error::IntegerDomainOutOfRange);
            }
            Ok(ScalarValue::bigint(i64::from(n as u32)))
        }
        Oid::TEXT | Oid::NAME | Oid::VARCHAR | Oid::BPCHAR | Oid::CHAR => {
            let mut s = if source == Oid::TIMESTAMPTZ
                && value.as_i64()?.and_then(Temporal::timestamp_infinity).is_none()
            {
                let micros = value.as_i64()?.ok_or(Error::InvalidTemporal)?;
                let offset = zone
                    .map(|z| z.offset_at_utc(micros.div_euclid(1_000_000)))
                    .transpose()?
                    .unwrap_or(0);
                Temporal::timestamptz_text(micros, offset).ok_or(Error::InvalidTemporal)?
            } else {
                render_view(view, source)?
            };
            if source == Oid::BPCHAR && target != Oid::BPCHAR {
                s.truncate(s.trim_end_matches(' ').len());
            }
            if target == Oid::NAME {
                let mut end = s.len().min(63);
                while !s.is_char_boundary(end) {
                    end -= 1;
                }
                s.truncate(end);
            } else if target == Oid::CHAR {
                if let ScalarValueView::Signed { value: n, .. } = view {
                    s = char::from(i8::try_from(n).map_err(|_| Error::IntegerDomainOutOfRange)? as u8)
                        .to_string();
                } else {
                    s = s.chars().take(1).collect();
                }
            } else if let Some(width) = result.max_chars() {
                let width = width as usize;
                if let Some((i, _)) = s.char_indices().nth(width) {
                    s.truncate(i);
                }
                if target == Oid::BPCHAR {
                    s.extend(std::iter::repeat_n(' ', width - s.chars().count()));
                }
            }
            Ok(text(s))
        }
        Oid::BYTEA => match view {
            ScalarValueView::Signed { value: n, .. }
                if matches!(source, Oid::INT2 | Oid::INT4 | Oid::INT8) =>
            {
                Ok(ScalarValue::binary(n.to_be_bytes()[8 - source.len_bytes() as usize..].into()))
            }
            ScalarValueView::Text { bytes, .. } if bytes.contains(&b'\\') => {
                bytea::input(std::str::from_utf8(bytes).map_err(|_| Error::InvalidText)?)
            }
            ScalarValueView::Binary { .. } | ScalarValueView::Text { .. } => {
                Ok(ScalarValue::binary(value.into_bytes()?))
            }
            _ => Err(Error::TypeMismatch),
        },
        Oid::NUMERIC => {
            // Same-OID casts may still round and check precision. A dynamic
            // result retains the input's scale, including trailing zeroes.
            let number = match view {
                ScalarValueView::Signed { .. } | ScalarValueView::Decimal { .. } => {
                    super::decimal_operand(view)?.cast(result)
                }
                _ => Decimal::parse_literal(render_view(view, source)?.trim().as_bytes(), result),
            }
            .map_err(|e| match e {
                DecimalError::InvalidLiteral => Error::InvalidText,
                _ => Error::Decimal(e),
            })?;
            Ok(ScalarValue::decimal_with_type(result, number)?)
        }
        Oid::FLOAT4 | Oid::FLOAT8 => {
            if let (ScalarValueView::Float32 { value: n, .. }, Oid::FLOAT8) = (view, target) {
                return Ok(ScalarValue::double(f64::from(n)));
            }
            let s = render_view(view, source)?;
            let n = s.trim().parse::<f64>().map_err(|_| Error::InvalidText)?;
            if target == Oid::FLOAT4 {
                if n.is_finite() && !(n as f32).is_finite() {
                    return Err(Error::FloatOutOfRange);
                }
                Ok(ScalarValue::float(n as f32))
            } else {
                Ok(ScalarValue::double(n))
            }
        }
        _ => Err(Error::TypeMismatch),
    }
}

pub(super) fn quantize(op: Implementation, n: &Decimal, places: i64) -> Result<ScalarValue, Error> {
    let scale = u8::try_from(places.max(0)).map_err(|_| Error::IntegerDomainOutOfRange)?;
    let ty = &decimal_type(MAX_PRECISION, scale)?;
    let value = match op {
        Implementation::Round => n.round(places, ty),
        Implementation::Trunc => n.truncate(places, ty),
        Implementation::Sign => Ok(Decimal::from_integer(if n.is_zero() {
            0
        } else if n.is_negative() {
            -1
        } else {
            1
        })),
        Implementation::Ceil | Implementation::Floor => {
            let whole = n.truncate(0, ty).map_err(Error::Decimal)?;
            if n.compare(&whole).is_eq() || n.is_negative() != (op == Implementation::Floor) {
                Ok(whole)
            } else {
                whole.add(&Decimal::from_integer(if n.is_negative() { -1 } else { 1 }), ty)
            }
        }
        _ => return Err(Error::TypeMismatch),
    }
    .map_err(Error::Decimal)?;
    Ok(ScalarValue::decimal(value)?)
}

pub(super) fn unary(
    function: Implementation,
    source: Oid,
    result: &SqlType,
    value: ScalarValue,
    source_type: &SqlType,
    context: super::EvalContext<'_>,
) -> Result<ScalarValue, Error> {
    if let Implementation::TypeOfValue(ty) = function {
        let value = ScalarValue::bigint(ty.into());
        value.validate_type(result)?;
        return Ok(value);
    }
    if value.is_null() {
        return Ok(ScalarValue::NULL);
    }
    let view = value.view(source_type)?;
    let value = match function {
        Implementation::QuoteIdent => {
            Ok(text(sql_types::postgres::identifier::quote(render_view(view, source)?)))
        }
        Implementation::NextValue => {
            let id =
                Oid::try_from(value.as_i64()?.ok_or(Error::TypeMismatch)?).map_err(|_| Error::InvalidText)?;
            context.next_value.ok_or(Error::MissingInput)?(id).map(ScalarValue::bigint)
        }
        Implementation::Convert | Implementation::RelationOid
            if result.oid() == Oid::REGCLASS && value.as_bytes().is_ok() =>
        {
            context.relation_reference.ok_or(Error::MissingInput)?(&value)
        }
        Implementation::Convert
            if source == Oid::REGCLASS && matches!(result.oid(), Oid::TEXT | Oid::VARCHAR | Oid::BPCHAR) =>
        {
            let label = context.relation_reference.ok_or(Error::MissingInput)?(&value)?;
            convert(label, &Oid::TEXT.sql_type(), Oid::TEXT, result, context.time_zone)
        }
        Implementation::Convert | Implementation::IntegerToMoney => {
            convert(value, source_type, source, result, context.time_zone)
        }
        Implementation::Identity => Ok(value),
        Implementation::Negate => match view {
            ScalarValueView::Signed { value: n, .. } => convert(
                ScalarValue::bigint(n.checked_neg().ok_or(Error::NegationOverflow)?),
                &Oid::INT8.sql_type(),
                source,
                result,
                context.time_zone,
            ),
            ScalarValueView::Float32 { value: n, .. } => Ok(ScalarValue::float(-n)),
            ScalarValueView::Float64 { value: n, .. } => Ok(ScalarValue::double(-n)),
            ScalarValueView::Decimal { value, .. } => {
                let n = value;
                let number =
                    Decimal::from_coefficient(-n.coefficient(), &decimal_type(MAX_PRECISION, n.scale())?)
                        .map_err(Error::Decimal)?;
                Ok(ScalarValue::decimal_with_type(result, number)?)
            }
            _ => Err(Error::TypeMismatch),
        },
        Implementation::Round
        | Implementation::Trunc
        | Implementation::Sign
        | Implementation::Ceil
        | Implementation::Floor => match view {
            ScalarValueView::Decimal { value: n, .. } => quantize(function, n, 0),
            ScalarValueView::Float64 { value: n, .. } => Ok(ScalarValue::double(match function {
                Implementation::Round => n.round_ties_even(),
                Implementation::Trunc => n.trunc(),
                Implementation::Ceil => n.ceil(),
                Implementation::Floor => n.floor(),
                Implementation::Sign if n == 0.0 => 0.0,
                Implementation::Sign => n.signum(),
                _ => return Err(Error::TypeMismatch),
            })),
            _ => Err(Error::TypeMismatch),
        },
        Implementation::Abs => match view {
            ScalarValueView::Float32 { value: n, .. } => Ok(ScalarValue::float(n.abs())),
            ScalarValueView::Float64 { value: n, .. } => Ok(ScalarValue::double(n.abs())),
            ScalarValueView::Decimal { value, .. } => {
                let number = value.absolute(result).map_err(Error::Decimal)?;
                Ok(ScalarValue::decimal_with_type(result, number)?)
            }
            _ => {
                let abs = super::numeric_function(view, result, None)?;
                convert(abs, result, source, result, context.time_zone)
            }
        },
        Implementation::Sha224 | Implementation::Sha256 | Implementation::Sha384 | Implementation::Sha512 => {
            use sha2::Digest;
            let data = view.as_bytes()?.ok_or(Error::TypeMismatch)?;
            let digest = match function {
                Implementation::Sha224 => sha2::Sha224::digest(data).as_slice().into(),
                Implementation::Sha256 => sha2::Sha256::digest(data).as_slice().into(),
                Implementation::Sha384 => sha2::Sha384::digest(data).as_slice().into(),
                Implementation::Sha512 => sha2::Sha512::digest(data).as_slice().into(),
                _ => unreachable!(),
            };
            Ok(ScalarValue::binary(digest))
        }
        Implementation::Length | Implementation::Octets => {
            let len = match view {
                ScalarValueView::Binary { bytes: b, .. } => b.len(),
                ScalarValueView::Text { bytes: b, .. } if function == Implementation::Octets => b.len(),
                ScalarValueView::Text { bytes: b, .. } => {
                    let s = std::str::from_utf8(b).map_err(|_| Error::InvalidText)?;
                    if source == Oid::BPCHAR { s.trim_end_matches(' ') } else { s }.chars().count()
                }
                _ => return Err(Error::TypeMismatch),
            };
            Ok(ScalarValue::bigint(len as i64))
        }
        Implementation::Cardinality => {
            let input = std::str::from_utf8(value.as_bytes()?.ok_or(Error::TypeMismatch)?)
                .map_err(|_| Error::InvalidText)?;
            let array = Array::parse(input, source).ok_or(Error::InvalidText)?;
            Ok(ScalarValue::bigint(array.elements.len() as i64))
        }
        Implementation::JsonArrayLength => {
            let input = std::str::from_utf8(value.as_bytes()?.ok_or(Error::TypeMismatch)?)
                .map_err(|_| Error::InvalidText)?.trim_start();
            if !input.starts_with('[') {
                let message = if input.starts_with('{') { "cannot get array length of a non-array" }
                    else { "cannot get array length of a scalar" };
                return Err(Error::Function(Box::new(sql_error::Diagnostic::error(
                    sql_error::SqlState::INVALID_PARAMETER_VALUE, message))));
            }
            let n = json::postgres::array_length(input).map_err(|_| Error::InvalidText)?;
            Ok(ScalarValue::bigint(n as i64))
        }
        Implementation::JsonTypeOf => {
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
        Implementation::ColumnSize | Implementation::StoredColumnSize => {
            let width = match source {
                Oid::JSONB => {
                    let raw = std::str::from_utf8(value.as_bytes()?.ok_or(Error::TypeMismatch)?)
                        .map_err(|_| Error::InvalidText)?;
                    json::postgres::binary_size(raw).map_err(|_| Error::InvalidText)?
                }
                Oid::JSON | Oid::TEXT | Oid::VARCHAR | Oid::BYTEA =>
                    4 + value.as_bytes()?.ok_or(Error::TypeMismatch)?.len(),
                oid if oid.len_bytes() > 0 => oid.len_bytes() as usize,
                _ => return Err(Error::Function(Box::new(sql_error::Diagnostic::error(
                    sql_error::SqlState::FEATURE_NOT_SUPPORTED, "unsupported type for pg_column_size")))),
            };
            // A short, uncompressed varlena in a tuple has a one-byte header
            // when its payload and that header fit in seven bits.
            let packed = function == Implementation::StoredColumnSize
                && source.len_bytes() == -1 && width <= 130;
            let width = if packed { width - 3 } else { width };
            Ok(ScalarValue::integer(i32::try_from(width).map_err(|_| Error::IntegerDomainOutOfRange)?))
        }
        Implementation::JsonbStripNulls => {
            let input = std::str::from_utf8(value.as_bytes()?.ok_or(Error::TypeMismatch)?)
                .map_err(|_| Error::InvalidText)?;
            Ok(text(json::postgres::strip_nulls(input).map_err(|_| Error::InvalidText)?))
        }
        Implementation::Lower | Implementation::Upper => {
            let s = render_view(view, source)?;
            Ok(text(if function == Implementation::Lower { s.to_lowercase() } else { s.to_uppercase() }))
        }
        _ => Err(Error::InvalidProgram),
    }?;
    value.validate_type(result)?;
    Ok(value)
}

pub(super) fn numeric(
    op: Arithmetic,
    left: ScalarValueView<'_>,
    right: ScalarValueView<'_>,
) -> Result<ScalarValue, Error> {
    use Arithmetic::*;
    let (ScalarValueView::Decimal { value: l, .. }, ScalarValueView::Decimal { value: r, .. }) =
        (left, right)
    else {
        return Err(Error::TypeMismatch);
    };
    if matches!(op, Divide | Modulo) && r.is_zero() {
        return Err(Error::DivisionByZero);
    }
    let target = match op {
        Add | Subtract | Multiply => Oid::NUMERIC.sql_type(),
        Modulo => decimal_type(MAX_PRECISION, l.scale().max(r.scale()))?,
        Divide => {
            // PG estimates the quotient using the first nonzero group of
            // four digits. Equal leading groups need one more output group.
            let leading = |v: &Decimal| {
                if v.is_zero() {
                    return (0, 0);
                }
                let digits = v.coefficient().magnitude().to_str_radix(10);
                let power = digits.len() as i32 - i32::from(v.scale()) - 1;
                let width = power.rem_euclid(4) as usize + 1;
                let group = digits
                    .bytes()
                    .chain(std::iter::repeat(b'0'))
                    .take(width)
                    .fold(0, |group, digit| group * 10 + i32::from(digit - b'0'));
                (power.div_euclid(4), group)
            };
            let (lw, ld) = leading(l);
            let (rw, rd) = leading(r);
            let weight = lw - rw - i32::from(ld <= rd);
            let digits = (16 - 4 * weight).clamp(0, MAX_SCALE.into()) as u8;
            decimal_type(MAX_PRECISION, digits.max(l.scale()).max(r.scale()))?
        }
    };
    let ty = &target;
    let n = match op {
        Add => l.add(r, ty),
        Subtract => l.sub(r, ty),
        Multiply => l.mul(r, ty),
        Divide => l.div(r, ty),
        Modulo => {
            let lhs = l.cast(ty).map_err(Error::Decimal)?;
            let rhs = r.cast(ty).map_err(Error::Decimal)?;
            Decimal::from_coefficient(lhs.coefficient() % rhs.coefficient(), ty)
        }
    };
    Ok(ScalarValue::decimal(n.map_err(Error::Decimal)?)?)
}

pub(super) fn like_pattern(pattern: &ScalarValue, escape: &ScalarValue) -> Result<ScalarValue, Error> {
    let (Some(pattern), Some(escape)) = (pattern.as_bytes()?, escape.as_bytes()?) else {
        return Err(Error::TypeMismatch);
    };
    let mut escape = std::str::from_utf8(escape)
        .map_err(|_| Error::InvalidText)?
        .chars();
    let marker = escape.next();
    let invalid = || {
        Error::Function(Box::new(sql_error::Diagnostic::error(
            sql_error::SqlState::INVALID_ESCAPE_SEQUENCE,
            "invalid escape sequence",
        )))
    };
    if escape.next().is_some() {
        return Err(invalid());
    }
    let mut chars = std::str::from_utf8(pattern)
        .map_err(|_| Error::InvalidText)?
        .chars();
    let mut out = String::from(r"\A");
    while let Some(c) = chars.next() {
        let literal = match c {
            c if Some(c) == marker => chars.next().ok_or_else(invalid)?,
            '%' => {
                out.push_str(".*");
                continue;
            }
            '_' => {
                out.push('.');
                continue;
            }
            c => c,
        };
        out.push_str(&regex::escape(literal.encode_utf8(&mut [0; 4])));
    }
    out.push_str(r"\z");
    Ok(out)
}

pub(super) fn power(base: f64, exponent: f64) -> Result<ScalarValue, Error> {
    use sql_error::{Diagnostic, SqlState};

    let invalid = |message| Error::Function(Box::new(Diagnostic::error(
        SqlState::INVALID_ARGUMENT_FOR_POWER_FUNCTION, message,
    )));
    if base == 0.0 && exponent < 0.0 {
        return Err(invalid("zero raised to a negative power is undefined"));
    }
    if base < 0.0 && exponent.is_finite() && exponent.trunc() != exponent {
        return Err(invalid("a negative number raised to a non-integer power yields a complex result"));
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
            SqlState::NUMERIC_VALUE_OUT_OF_RANGE, message,
        ))));
    }
    Ok(ScalarValue::double(result))
}

pub(super) fn timestamp_difference(left: &ScalarValue, right: &ScalarValue) -> Result<ScalarValue, Error> {
    let (Some(left), Some(right)) = (left.as_i64()?, right.as_i64()?) else {
        return Ok(ScalarValue::NULL);
    };
    if Temporal::timestamp_infinity(left).is_some() || Temporal::timestamp_infinity(right).is_some() {
        return Err(Error::TemporalFieldOverflow);
    }
    let diff = left.checked_sub(right).ok_or(Error::TemporalFieldOverflow)?;
    const DAY: i64 = 86_400_000_000;
    let days = i32::try_from(diff / DAY).map_err(|_| Error::TemporalFieldOverflow)?;
    Ok(text(pg_interval::Interval::new(0, days, diff % DAY).to_postgres()))
}

const MICROS_PER_DAY: i64 = 86_400_000_000;

pub(super) fn shift_date(date: &ScalarValue, days: &ScalarValue, subtract: bool) -> Result<ScalarValue, Error> {
    let start = date.as_i64()?.ok_or(Error::TypeMismatch)?;
    let n = days.as_i64()?.ok_or(Error::TypeMismatch)?;
    let shifted = if subtract { start.checked_sub(n) } else { start.checked_add(n) }
        .ok_or(Error::TemporalFieldOverflow)?;
    let micros = shifted.checked_mul(MICROS_PER_DAY).ok_or(Error::TemporalFieldOverflow)?;
    values::CalendarDateTime::from_epoch(Some(micros)).ok_or(Error::TemporalFieldOverflow)?;
    Ok(ScalarValue::bigint(shifted))
}

pub(super) fn extract(
    source: Oid,
    field: &ScalarValue,
    value: &ScalarValue,
    zone: Option<&dyn values::TimestampTimeZone>,
) -> Result<ScalarValue, Error> {
    let field = field.as_bytes()?.ok_or(Error::TypeMismatch)?.to_ascii_lowercase();
    let unsupported = || Error::Function(Box::new(sql_error::Diagnostic::error(
        sql_error::SqlState::FEATURE_NOT_SUPPORTED, "unit not supported for this temporal type",
    )));
    let integer = |n: i64| ScalarValue::decimal(Decimal::from_integer(n.into())).map_err(Error::from);
    let micros = if source == Oid::INTERVAL {
        let bytes = value.as_bytes()?.ok_or(Error::TypeMismatch)?;
        let raw = std::str::from_utf8(bytes).map_err(|_| Error::InvalidText)?;
        let interval = pg_interval::Interval::from_postgres(raw).map_err(|_| Error::InvalidTemporal)?;
        if field == b"hour" {
            // Interval hours retain their sign and are not reduced modulo 24.
            return integer(interval.microseconds / 3_600_000_000);
        }
        if field != b"epoch" { return Err(unsupported()); }
        let months = i128::from(interval.months);
        let days = i128::from(interval.days) + months % 12 * 30;
        ((months / 12 * 31_557_600 + days * 86_400) * 1_000_000) + i128::from(interval.microseconds)
    } else {
        let raw = value.as_i64()?.ok_or(Error::TypeMismatch)?;
        if source == Oid::DATE && field == b"epoch" {
            return integer(raw.checked_mul(86_400).ok_or(Error::TemporalFieldOverflow)?);
        }
        if field != b"epoch" {
            let local = if source == Oid::TIMESTAMPTZ {
                let offset = zone.map(|z| z.offset_at_utc(raw.div_euclid(1_000_000))).transpose()?.unwrap_or(0);
                raw.checked_add(i64::from(offset) * 1_000_000).ok_or(Error::TemporalFieldOverflow)?
            } else { raw };
            let days = if source == Oid::DATE { raw } else { local.div_euclid(MICROS_PER_DAY) };
            // Unix day zero was Thursday. ISO weeks start on Monday.
            return match field.as_slice() {
                b"hour" if source != Oid::DATE => integer(local.rem_euclid(MICROS_PER_DAY) / 3_600_000_000),
                b"isodow" => integer((days + 3).rem_euclid(7) + 1),
                b"dow" => integer((days + 4).rem_euclid(7)),
                _ => Err(unsupported()),
            };
        }
        i128::from(raw)
    };
    let sign = if micros < 0 { "-" } else { "" };
    let magnitude = micros.unsigned_abs();
    input(format!("{sign}{}.{:06}", magnitude / 1_000_000, magnitude % 1_000_000), Oid::NUMERIC, -1)
}

pub(super) fn shift_timestamp(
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
    let interval = crate::interval::parse(input)?;
    if crate::interval::infinity(&interval).is_some() {
        let end = if (interval.months < 0) != subtract { i64::MIN } else { i64::MAX };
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
        if months == 0 && days == 0 { continue; }
        let offset = zone.map(|z| z.offset_at_utc(utc.div_euclid(1_000_000))).transpose()?.unwrap_or(0);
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
        let offset = zone.map(|z| z.offset_at_local(next.div_euclid(1_000_000))).transpose()?.unwrap_or(0);
        utc = checked(next.checked_sub(i64::from(offset) * 1_000_000))?;
    }
    let result = checked(utc.checked_add(checked(interval.microseconds.checked_mul(sign))?))?;
    CalendarDateTime::from_epoch(Some(result)).ok_or(Error::TemporalFieldOverflow)?;
    Ok(ScalarValue::bigint(result))
}

pub(super) fn convert_to(value: ScalarValue, encoding: ScalarValueView<'_>) -> Result<ScalarValue, Error> {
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
        None => Err(Error::Function(Box::new(Diagnostic::error(SqlState::INVALID_PARAMETER_VALUE,
            format!(r#"invalid destination encoding name "{name}""#))))),
    }
}

pub(super) fn encode(data: &ScalarValue, format: &ScalarValue) -> Result<ScalarValue, Error> {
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

pub(super) fn jsonb_bytes(value: ScalarValueView<'_>) -> Option<&[u8]> {
    match value {
        ScalarValueView::Text { bytes, declaration, .. } | ScalarValueView::Binary { bytes, declaration, .. }
            if declaration.oid() == Oid::JSONB => Some(bytes),
        _ => None,
    }
}

fn json_input(value: &ScalarValue) -> Result<&str, Error> {
    std::str::from_utf8(value.as_bytes()?.ok_or(Error::TypeMismatch)?)
        .map_err(|_| Error::InvalidText)
}

pub(super) fn jsonb_concat(left: &ScalarValue, right: &ScalarValue) -> Result<ScalarValue, Error> {
    json::postgres::concat(json_input(left)?, json_input(right)?)
        .map(text).map_err(|_| Error::InvalidText)
}

pub(super) fn jsonb_contains(document: &ScalarValue, query: &ScalarValue) -> Result<ScalarValue, Error> {
    json::postgres::contains(json_input(document)?, json_input(query)?)
        .map(ScalarValue::boolean).map_err(|_| Error::InvalidText)
}

pub(super) fn jsonb_exists(document: &ScalarValue, key: &ScalarValue) -> Result<ScalarValue, Error> {
    let raw = std::str::from_utf8(document.as_bytes()?.ok_or(Error::TypeMismatch)?)
        .map_err(|_| Error::InvalidText)?;
    let key = std::str::from_utf8(key.as_bytes()?.ok_or(Error::TypeMismatch)?)
        .map_err(|_| Error::InvalidText)?;
    Ok(ScalarValue::boolean(json::postgres::exists(raw, key).map_err(|_| Error::InvalidText)?))
}

pub(super) fn json_field(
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
pub fn regexp_replace(input: &str, pattern: &str, replacement: &str, flags: &str)
    -> Result<String, sql_error::Diagnostic>
{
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
            _ => return Err(Diagnostic::error(SqlState::INVALID_PARAMETER_VALUE,
                format!("invalid regular expression option: \"{flag}\""))),
        }
    }
    let escaped;
    let pattern = if literal {
        escaped = regex::escape(pattern);
        &escaped
    } else { pattern };
    let re = regex::RegexBuilder::new(pattern).case_insensitive(insensitive)
        .dot_matches_new_line(dot_newline).multi_line(multiline)
        .ignore_whitespace(expanded && !literal).build()
        .map_err(|_| Diagnostic::error(SqlState::INVALID_REGULAR_EXPRESSION, "invalid regular expression"))?;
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
                Some(other) => { result.push('\\'); result.push(other); }
            }
        }
        end = matched.end();
        if !global { break; }
    }
    result.push_str(&input[end..]);
    Ok(result)
}

/// PostgreSQL stores months, days and sub-day microseconds independently.
pub fn make_interval([years, months, weeks, days, hours, minutes]: [i32; 6], seconds: f64) -> Option<ScalarValue> {
    let months = years.checked_mul(12)?.checked_add(months)?;
    let days = weeks.checked_mul(7)?.checked_add(days)?;
    let micros = (seconds * 1_000_000.0).round_ties_even();
    if !(i64::MIN as f64..-(i64::MIN as f64)).contains(&micros) { return None; }
    let base = (i64::from(hours) * 60 + i64::from(minutes)).checked_mul(60_000_000)?;
    let time = base.checked_add(micros as i64)?;
    Some(crate::interval::value_of(pg_interval::Interval::new(months, days, time)))
}

pub fn text_array(elements: Vec<Option<String>>) -> ScalarValue {
    text(Array { lower: 1, elements }.to_string())
}

pub(super) fn array_push(
    ty: Oid, prepend: bool, left: &ScalarValue, right: &ScalarValue,
) -> Result<ScalarValue, Error> {
    let (input, item) = if prepend { (right, left) } else { (left, right) };
    let raw = std::str::from_utf8(input.as_bytes()?.unwrap_or(b"{}")).map_err(|_| Error::InvalidText)?;
    let mut array = Array::parse(raw, ty).ok_or(Error::InvalidText)?;
    let element = ty.array_element().ok_or(Error::InvalidProgram)?;
    let value = if item.is_null() { None } else { Some(render(item, element)?) };
    if prepend { array.elements.insert(0, value); } else { array.elements.push(value); }
    Ok(text(array.to_string()))
}

/// Bound array arguments are stable across the rows of one execution.
/// Keep the index out of the plan so rebinding cannot reuse an earlier set.
#[derive(Default)]
pub struct ArrayMembership {
    entries: std::cell::RefCell<std::collections::HashMap<usize, Members>>,
}

struct Members {
    source: ScalarValue,
    ty: Oid,
    keys: std::collections::HashSet<String>,
    has_null: bool,
}

impl ArrayMembership {
    pub(super) fn lookup(
        &self,
        slot: usize,
        ty: Oid,
        array: &ScalarValue,
        key: &ScalarValue,
    ) -> Result<ScalarValue, Error> {
        let Some(bytes) = array.as_bytes()? else { return Ok(ScalarValue::NULL) };
        let mut entries = self.entries.borrow_mut();
        // A nested execution can use the same slot with different parameters.
        // Retaining the source also keeps shared byte storage alive.
        let matches = entries.get(&slot).is_some_and(|entry| {
            entry.ty == ty && entry.source.as_bytes().ok().flatten().is_some_and(|old| {
                std::ptr::eq(old, bytes) || old == bytes
            })
        });
        if !matches {
            let literal = std::str::from_utf8(bytes).map_err(|_| Error::InvalidText)?;
            let values = Array::parse(literal, ty).ok_or(Error::InvalidText)?.elements;
            let has_null = values.iter().any(Option::is_none);
            let keys = values.into_iter().flatten().collect();
            entries.insert(slot, Members { source: array.clone(), ty, keys, has_null });
        }
        let set = &entries[&slot];
        membership(ty, key, set.keys.is_empty() && !set.has_null, set.has_null, |item| set.keys.contains(item))
    }
}

fn membership(
    ty: Oid,
    key: &ScalarValue,
    empty: bool,
    has_null: bool,
    contains: impl FnOnce(&str) -> bool,
) -> Result<ScalarValue, Error> {
    if empty {
        return Ok(ScalarValue::boolean(false));
    }
    if key.is_null() {
        return Ok(ScalarValue::NULL);
    }
    let needle = render(key, ty.array_element().ok_or(Error::InvalidProgram)?)?;
    Ok(if contains(&needle) {
        ScalarValue::boolean(true)
    } else if has_null {
        ScalarValue::NULL
    } else {
        ScalarValue::boolean(false)
    })
}

pub(super) fn array(
    op: super::BinaryOp,
    left: &ScalarValue,
    right: &ScalarValue,
) -> Result<ScalarValue, Error> {
    use sql_error::{Diagnostic, SqlState};
    let element = ty.array_element().ok_or(Error::InvalidProgram)?;
    let mut array = match base.as_bytes()? {
        Some(bytes) => Array::parse(
            std::str::from_utf8(bytes).map_err(|_| Error::InvalidText)?,
            ty,
        )
        .ok_or(Error::InvalidText)?,
        None => Array {
            lower: 1,
            elements: Vec::new(),
        },
    };
    let array = Array::parse(literal, ty).ok_or(Error::InvalidText)?;
    let values = array.elements;
    match (op, right.as_i64().ok().flatten(), right.as_bytes().ok().flatten()) {
        (ArrayElement(_), Some(index), _) => {
            let Some(offset) =
                index.checked_sub(i64::from(array.lower)).and_then(|n| usize::try_from(n).ok())
            else {
                return Ok(ScalarValue::NULL);
            };
            let Some(Some(value)) = values.get(offset) else { return Ok(ScalarValue::NULL) };
            match ty.array_element() {
                Some(Oid::FLOAT4) => Ok(ScalarValue::float(value.parse().map_err(|_| Error::InvalidText)?)),
                Some(Oid::FLOAT8) => Ok(ScalarValue::double(value.parse().map_err(|_| Error::InvalidText)?)),
                Some(Oid::UUID) => input(value.clone(), Oid::UUID, -1),
                Some(Oid::INT2 | Oid::INT4 | Oid::INT8 | Oid::OID) => {
                    Ok(ScalarValue::bigint(value.parse().map_err(|_| Error::InvalidText)?))
                }
                _ => Ok(text(value.clone())),
            }
        }
        (ArrayPredicate(_, predicate), _, Some(rhs)) => {
            use sql_types::postgres::routines::ArrayPredicate::*;
            let rhs = std::str::from_utf8(rhs).map_err(|_| Error::InvalidText)?;
            let other = Array::parse(rhs, ty).ok_or(Error::InvalidText)?.elements;
            let (haystack, needles) = match predicate {
                ContainedBy => (other, values),
                Contains | Overlap => (values, other),
            };
            // NULL never compares equal, including to another NULL.
            let set: std::collections::HashSet<_> = haystack.into_iter().flatten().collect();
            let found = match predicate {
                Overlap => needles.iter().flatten().any(|item| set.contains(item)),
                Contains | ContainedBy => {
                    needles.iter().all(|item| item.as_ref().is_some_and(|value| set.contains(value)))
                }
            };
            Ok(ScalarValue::bigint(found.into()))
        }
        (ArrayConcat(_), _, Some(rhs)) => {
            let rhs = std::str::from_utf8(rhs).map_err(|_| Error::InvalidText)?;
            let mut result = Array::parse(rhs, ty).ok_or(Error::InvalidText)?;
            if !values.is_empty() {
                result.lower = array.lower;
                result.elements.splice(0..0, values);
            }
            Ok(text(result.to_string()))
        }
        (ArrayMember(_), _, _) => membership(ty, right, values.is_empty(), values.iter().any(Option::is_none), |needle| {
            values.iter().flatten().any(|item| item == needle)
        }),
        (ArrayUpper(_), Some(1), _) if !values.is_empty() => {
            Ok(ScalarValue::bigint(i64::from(array.lower) + values.len() as i64 - 1))
        }
        (ArrayLength(_), Some(1), _) if !values.is_empty() => Ok(ScalarValue::bigint(values.len() as i64)),
        (ArrayLength(_) | ArrayUpper(_), _, _) => Ok(ScalarValue::NULL),
        (ArrayToString(_), _, Some(separator)) => {
            let separator = std::str::from_utf8(separator).map_err(|_| Error::InvalidText)?;
            Ok(text(values.into_iter().flatten().collect::<Vec<_>>().join(separator)))
        }
        _ => Err(Error::TypeMismatch),
    }
    // The PostgreSQL array limit is MaxAllocSize divided by sizeof(Datum).
    const MAX_ITEMS: i64 = ((1 << 30) - 1) / 8;
    let count = upper - lower + 1;
    if count > MAX_ITEMS {
        return Err(Error::Function(Box::new(Diagnostic::error(
            SqlState::PROGRAM_LIMIT_EXCEEDED,
            format!("array size exceeds the maximum allowed ({MAX_ITEMS})"),
        ))));
    }
    if upper >= i64::from(i32::MAX) {
        return Err(Error::Function(Box::new(Diagnostic::error(
            SqlState::PROGRAM_LIMIT_EXCEEDED,
            format!("array lower bound is too large: {lower}"),
        ))));
    }
    let count = count as usize;
    // Every unassigned gap requires at least the four bytes of NULL.
    if count.saturating_sub(array.elements.len() + edits.len()) > max_bytes / 4 {
        return Err(Error::ProgramLimit);
    }
    let prefix = if array.elements.is_empty() {
        0
    } else {
        (i64::from(array.lower) - lower) as usize
    };
    array.elements.resize_with(count, || None);
    array.elements.rotate_right(prefix);
    array.lower = lower.try_into().map_err(|_| Error::ProgramLimit)?;
    for (index, value) in edits {
        array.elements[(index - lower) as usize] = value;
    }
    Ok(text(array.to_string()))
}

pub(super) fn array_access(
    ty: Oid,
    left: &ScalarValue,
    right: &ScalarValue,
    membership: bool,
) -> Result<ScalarValue, Error> {
    let Some(bytes) = left.as_bytes()? else {
        return Ok(ScalarValue::NULL);
    };
    let literal = std::str::from_utf8(bytes).map_err(|_| Error::InvalidText)?;
    let array = Array::parse(literal, ty).ok_or(Error::InvalidText)?;
    let values = array.elements;
    if membership {
        if values.is_empty() {
            return Ok(ScalarValue::bigint(0));
        }
        if right.is_null() {
            return Ok(ScalarValue::NULL);
        }
        let needle = if let Ok(Some(bytes)) = right.as_bytes() {
            std::str::from_utf8(bytes)
                .map_err(|_| Error::InvalidText)?
                .to_owned()
        } else {
            render(right, ty.array_element().ok_or(Error::InvalidProgram)?)?
        };
        if values.iter().flatten().any(|item| item == &needle) {
            Ok(ScalarValue::bigint(1))
        } else if values.iter().any(Option::is_none) {
            Ok(ScalarValue::NULL)
        } else {
            Ok(ScalarValue::bigint(0))
        }
    } else {
        let Some(index) = right.as_i64()? else {
            return Ok(ScalarValue::NULL);
        };
        let Some(offset) = index
            .checked_sub(i64::from(array.lower))
            .and_then(|n| usize::try_from(n).ok())
        else {
            return Ok(ScalarValue::NULL);
        };
        let Some(Some(value)) = values.get(offset) else {
            return Ok(ScalarValue::NULL);
        };
        match ty.array_element() {
            Some(Oid::FLOAT4) => Ok(ScalarValue::float(
                value.parse().map_err(|_| Error::InvalidText)?,
            )),
            Some(Oid::FLOAT8) => Ok(ScalarValue::double(
                value.parse().map_err(|_| Error::InvalidText)?,
            )),
            Some(Oid::INT2 | Oid::INT4 | Oid::OID | Oid::REGCLASS) => Ok(ScalarValue::bigint(
                value.parse().map_err(|_| Error::InvalidText)?,
            )),
            _ => Ok(text(value.clone())),
        }
    }
}
