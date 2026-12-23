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
    postgres::{routines::SessionFunction, Array},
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
            let value = text
                .trim_ascii()
                .parse::<i128>()
                .map_err(|e| match e.kind() {
                    std::num::IntErrorKind::PosOverflow | std::num::IntErrorKind::NegOverflow => {
                        FunctionError::IntegerDomainOutOfRange
                    }
                    _ => FunctionError::InvalidIntegerLiteral(target, text.into_owned()),
                })?;
            exact_to_integer(target, value, overflow)
        }
        ScalarValueView::Signed { value, .. } => {
            exact_to_integer(target, i128::from(value), overflow)
        }
        ScalarValueView::Decimal { value, .. } => {
            exact_to_integer(target, value.round_to_i128_saturating(), overflow)
        }
        ScalarValueView::Float32 { value, .. } => {
            floating_to_integer(target, f64::from(value), overflow)
        }
        ScalarValueView::Float64 { value, .. } => floating_to_integer(target, value, overflow),
        _ => Err(FunctionError::TypeMismatch),
    }
}

fn exact_to_integer(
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

pub fn postgres_input(
    value: String,
    target: Oid,
    modifier: i32,
) -> Result<ScalarValue, FunctionError> {
    let result = SqlType::from_catalog(target, modifier, target.default_collation())
        .ok_or(FunctionError::InvalidText)?;
    convert_representation(
        None,
        text(value),
        &Oid::TEXT.sql_type(),
        Oid::UNKNOWN,
        &result,
    )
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
        ScalarValueView::Signed { value: n, .. } if source == Oid::TID => {
            sql_types::postgres::TupleId::unpack(n)
                .ok_or(FunctionError::InvalidText)?
                .to_string()
        }
        ScalarValueView::Signed { value: n, .. } if source == Oid::DATE => {
            Temporal::Date(n.try_into().ok())
                .iso_text()
                .ok_or(FunctionError::InvalidTemporal)?
        }
        ScalarValueView::Signed { value: n, .. }
            if matches!(source, Oid::TIMESTAMP | Oid::TIMESTAMPTZ) =>
        {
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
        ScalarValueView::Float32 { value: n, .. } => n.to_string(),
        ScalarValueView::Float64 { value: n, .. } => n.to_string(),
        ScalarValueView::Decimal { value: n, .. } => n.to_sql_text(),
        ScalarValueView::Text {
            bytes, collation, ..
        } => {
            let mut result = String::new();
            append_text(&mut result, bytes, collation, source)?;
            result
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
            sql_types::postgres::parse_boolean(&text).ok_or(FunctionError::InvalidText)?
        }
        _ => return Err(FunctionError::TypeMismatch),
    };
    Ok(ScalarValue::boolean(flag))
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
    if matches!(target, Oid::TEXT | Oid::VARCHAR | Oid::BPCHAR) {
        if source == Oid::REGCLASS_ARRAY {
            let raw = render(Some(context), value.view(source_type)?, source)?;
            let mut array = Array::parse(&raw, source).ok_or(FunctionError::InvalidText)?;
            for item in array.elements.iter_mut().flatten() {
                let oid = item
                    .parse::<u32>()
                    .map_err(|_| FunctionError::InvalidText)?;
                let label = context
                    .services
                    .relation_reference(&ScalarValue::bigint(oid.into()))?;
                *item = postgres_text(&label, Oid::TEXT)?;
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
    match target {
        Oid::INET | Oid::CIDR => {
            let network = sql_types::postgres::Network::parse(
                &render(context, view, source)?,
                target == Oid::CIDR,
            )
            .ok_or(FunctionError::InvalidText)?;
            Ok(text(network.to_string()))
        }
        Oid::LSEG | Oid::BOX | Oid::PATH | Oid::POLYGON => {
            let geometry =
                sql_types::postgres::Geometry::parse(&render(context, view, source)?, target)
                    .map_err(|err| match err {
                        sql_types::postgres::PointError::Syntax => FunctionError::InvalidText,
                        sql_types::postgres::PointError::Range => FunctionError::FloatOutOfRange,
                    })?;
            Ok(text(geometry.to_string()))
        }
        Oid::INTERVAL => {
            let input = render(context, view, source)?;
            let input = input.trim();
            if input.is_empty() {
                return Err(FunctionError::InvalidTemporal);
            }
            let interval = if input.starts_with('P') {
                pg_interval::Interval::from_iso(input)
            } else if input.starts_with('@') {
                pg_interval::Interval::from_postgres_verbose(input)
            } else {
                pg_interval::Interval::from_postgres(input)
            }
            .map_err(|_| FunctionError::InvalidTemporal)?;
            Ok(text(interval.to_postgres()))
        }
        Oid::POINT => {
            let point = sql_types::postgres::Point::parse(&render(context, view, source)?)
                .map_err(|e| match e {
                    sql_types::postgres::PointError::Syntax => FunctionError::InvalidText,
                    sql_types::postgres::PointError::Range => FunctionError::FloatOutOfRange,
                })?;
            Ok(text(point.to_string()))
        }
        Oid::MONEY => {
            if let ScalarValueView::Signed { value: n, .. } = view {
                return if source == Oid::MONEY {
                    Ok(value)
                } else {
                    n.checked_mul(100)
                        .map(ScalarValue::bigint)
                        .ok_or(FunctionError::IntegerDomainOutOfRange)
                };
            }
            let input = render(context, view, source)?;
            sql_types::postgres::Money::parse(&input)
                .map(|n| ScalarValue::bigint(n.0))
                .ok_or(FunctionError::InvalidText)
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
        Oid::INT2_VECTOR
        | Oid::OID_VECTOR
        | Oid::FLOAT4_ARRAY
        | Oid::FLOAT8_ARRAY
        | Oid::NUMERIC_ARRAY
        | Oid::POINT_ARRAY
        | Oid::INT4_ARRAY
        | Oid::INT8_ARRAY
        | Oid::CHAR_ARRAY
        | Oid::INT2_ARRAY
        | Oid::OID_ARRAY
        | Oid::REGCLASS_ARRAY
        | Oid::TEXT_ARRAY => {
            let input = render(context, view, source)?;
            if let (Some(from), Some(to)) = (source.array_element(), target.array_element()) {
                if from != to && !matches!(target, Oid::INT2_VECTOR | Oid::OID_VECTOR) {
                    let mut array = Array::parse(&input, source).ok_or(FunctionError::InvalidText)?;
                    for item in array.elements.iter_mut().flatten() {
                        let value = postgres_input(std::mem::take(item), from, -1)?;
                        let converted = convert_representation(context, value, &from.sql_type(), from, &to.sql_type())?;
                        *item = postgres_text(&converted, to)?;
                    }
                    return Ok(text(array.to_string()));
                }
            }
            let ty = if source == Oid::INT2_VECTOR && target == Oid::INT2_ARRAY {
                source
            } else {
                target
            };
            let mut array = Array::parse_input(&input, ty)
                .map_err(|error| FunctionError::InvalidArray(error, input))?;
            if target == Oid::NUMERIC_ARRAY {
                let number = SqlType::from_catalog(Oid::NUMERIC, result.typmod(), Oid::INVALID)
                    .ok_or(FunctionError::InvalidProgram)?;
                for item in array.elements.iter_mut().flatten() {
                    *item = Decimal::parse_literal(item.trim().as_bytes(), &number)
                        .map_err(|error| match error {
                            DecimalError::InvalidLiteral => FunctionError::InvalidNumericLiteral(std::mem::take(item)),
                            _ => FunctionError::Decimal(error),
                        })?
                        .to_sql_text();
                }
            }
            if matches!(target, Oid::INT2_VECTOR | Oid::OID_VECTOR) {
                Ok(text(
                    array
                        .elements
                        .into_iter()
                        .flatten()
                        .collect::<Vec<_>>()
                        .join(" "),
                ))
            } else {
                Ok(text(array.to_string()))
            }
        }
        Oid::ACLITEM => render(context, view, source)?
            .parse::<sql_types::postgres::acl::AclItem>()
            .map(|item| text(item.to_string()))
            .map_err(FunctionError::InvalidAclItem),
        Oid::JSON | Oid::JSONB => {
            let raw = render(context, view, source)?;
            json::validate(raw.as_bytes(), Default::default())
                .map_err(|_| FunctionError::InvalidText)?;
            // PostgreSQL json retains the original whitespace and duplicate keys.
            Ok(text(raw))
        }
        Oid::DATE | Oid::TIMESTAMP | Oid::TIMESTAMPTZ => {
            if target == source && result.typmod() == source_type.typmod() {
                return Ok(value);
            }
            if matches!(target, Oid::TIMESTAMP | Oid::TIMESTAMPTZ)
                && matches!(source, Oid::TIMESTAMP | Oid::TIMESTAMPTZ)
                && result.typmod() == -1
            {
                return Ok(value);
            }
            let mut literal = render(context, view, source)?;
            if literal.trim().eq_ignore_ascii_case("epoch") {
                return Ok(ScalarValue::bigint(0));
            }
            if target == Oid::DATE {
                let digits = literal.trim();
                if (6..=8).contains(&digits.len()) && digits.bytes().all(|b| b.is_ascii_digit()) {
                    let (year, rest) = digits.split_at(digits.len() - 4);
                    let mut y = year.parse::<u16>().map_err(|_| FunctionError::InvalidTemporal)?;
                    if year.len() == 2 {
                        y += if y < 70 { 2000 } else { 1900 };
                    }
                    let (month, day) = rest.split_at(2);
                    if !("01"..="12").contains(&month) || !("01"..="31").contains(&day) {
                        return Err(FunctionError::DateOutOfRange(literal, true));
                    }
                    literal = format!("{y:04}-{month}-{day}");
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
            let ty = if target == Oid::DATE {
                if matches!(source, Oid::TIMESTAMP | Oid::TIMESTAMPTZ) {
                    literal.truncate(10);
                }
                sql_types::TemporalType::Date
            } else {
                if literal.len() == 10 {
                    literal.push_str(" 00:00:00");
                }
                let precision = sql_types::FractionalSecondsPrecision::new(
                    result.typmod().try_into().unwrap_or(6),
                )
                .ok_or(FunctionError::InvalidTemporal)?;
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
                _ if target == Oid::DATE && literal.as_bytes().get(4) == Some(&b'-')
                    && literal.as_bytes().get(7) == Some(&b'-') =>
                {
                    Err(FunctionError::DateOutOfRange(render(context, view, source)?, false))
                }
                _ if target == Oid::DATE => Err(FunctionError::InvalidDate(literal)),
                _ if literal.as_bytes().get(4) == Some(&b'-')
                    && literal.as_bytes().get(7) == Some(&b'-') =>
                {
                    Err(FunctionError::TemporalFieldOverflow)
                }
                _ => Err(FunctionError::InvalidTemporal),
            }
        }
        Oid::BOOL => boolean(view),
        Oid::INT2 | Oid::INT4 | Oid::INT8 | Oid::XID8 => {
            let integer = result
                .integer_width()
                .ok_or(FunctionError::InvalidProgram)?;
            let bigint = Oid::INT8.sql_type();
            let v = match view {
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
                ScalarValueView::Float32 { value: n, .. } => {
                    ScalarValueView::float32(n.round_ties_even())
                }
                ScalarValueView::Float64 { value: n, .. } => {
                    ScalarValueView::float64(n.round_ties_even())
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
                if !(i64::from(i32::MIN)..=i64::from(u32::MAX)).contains(&n) {
                    return Err(FunctionError::IntegerDomainOutOfRange);
                }
                return Ok(ScalarValue::bigint(i64::from(n as u32)));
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
                let mut end = s.len().min(63);
                while !s.is_char_boundary(end) {
                    end -= 1;
                }
                s.truncate(end);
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
            ScalarValueView::Signed { value: n, .. }
                if matches!(source, Oid::INT2 | Oid::INT4 | Oid::INT8) =>
            {
                Ok(ScalarValue::binary(
                    n.to_be_bytes()[8 - source.len_bytes() as usize..].into(),
                ))
            }
            ScalarValueView::Text {
                bytes, collation, ..
            } if bytes.starts_with(b"\\x") => {
                let hex = decode_text(&bytes[2..], collation)?;
                let mut digits = hex.as_ref();
                let mut bytes = Vec::with_capacity(digits.len() / 2);
                while !digits.is_empty() {
                    let (pair, rest) = digits
                        .split_at_checked(2)
                        .ok_or(FunctionError::InvalidText)?;
                    bytes.push(
                        u8::from_str_radix(pair, 16).map_err(|_| FunctionError::InvalidText)?,
                    );
                    digits = rest;
                }
                Ok(ScalarValue::binary(bytes.into()))
            }
            ScalarValueView::Binary { .. } | ScalarValueView::Text { .. } => {
                Ok(ScalarValue::binary(value.into_bytes()?))
            }
            _ => Err(FunctionError::TypeMismatch),
        },
        Oid::NUMERIC => {
            // Same-OID casts may still round and check precision. A dynamic
            // result retains the input's scale, including trailing zeroes.
            let number = match view {
                ScalarValueView::Signed { .. } | ScalarValueView::Decimal { .. } => {
                    decimal_operand(view)?.cast(result)
                }
                _ => {
                    Decimal::parse_literal(render(context, view, source)?.trim().as_bytes(), result)
                }
            }
            .map_err(|e| match e {
                DecimalError::InvalidLiteral => FunctionError::InvalidText,
                _ => FunctionError::Decimal(e),
            })?;
            Ok(ScalarValue::decimal_with_type(result, number)?)
        }
        Oid::FLOAT4 | Oid::FLOAT8 => {
            if let (ScalarValueView::Float32 { value: n, .. }, Oid::FLOAT8) = (view, target) {
                return Ok(ScalarValue::double(f64::from(n)));
            }
            let s = render(context, view, source)?;
            let n = s
                .trim()
                .parse::<f64>()
                .map_err(|_| FunctionError::InvalidText)?;
            if target == Oid::FLOAT4 {
                if n.is_finite() && !(n as f32).is_finite() {
                    return Err(FunctionError::FloatOutOfRange);
                }
                Ok(ScalarValue::float(n as f32))
            } else {
                Ok(ScalarValue::double(n))
            }
        }
        _ => Err(FunctionError::TypeMismatch),
    }
}
