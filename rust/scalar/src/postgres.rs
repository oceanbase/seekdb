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

use super::{cast_integer, Error, OverflowPolicy, ScalarValue, ScalarValueView};
use charset::TextCollation;
use sql_types::postgres::routines::{Arithmetic, Implementation};
use sql_types::postgres::Oid;
use sql_types::SqlType;
use values::decimal::{Decimal, DecimalError, MAX_PRECISION, MAX_SCALE};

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

pub fn diagnostic_value(value: &ScalarValue, source: Oid) -> Result<String, Error> {
    if value.is_null() {
        return Ok("null".into());
    }
    if source == Oid::BOOL {
        return Ok(if value.as_i64()? == Some(0) { "f" } else { "t" }.into());
    }
    let mut result = render(value, source)?;
    if result.len() > 64 {
        result.truncate(result.floor_char_boundary(64));
        result.push_str("...");
    }
    Ok(result)
}

pub fn input(value: String, target: Oid, modifier: i32) -> Result<ScalarValue, Error> {
    let result =
        SqlType::from_catalog(target, modifier, target.default_collation()).ok_or(Error::InvalidText)?;
    convert(text(value), &Oid::TEXT.sql_type(), Oid::UNKNOWN, &result)
}
fn render_view(value: ScalarValueView<'_>, source: Oid) -> Result<String, Error> {
    Ok(match value {
        ScalarValueView::Signed { value: n, .. } if source == Oid::MONEY => {
            sql_types::postgres::Money(n).to_string()
        }
        ScalarValueView::Signed { value: n, .. } if source == Oid::PG_LSN => {
            sql_types::postgres::Lsn::unpack(n).to_string()
        }
        ScalarValueView::Signed { value: n, .. } if source == Oid::TID => {
            sql_types::postgres::TupleId::unpack(n).ok_or(Error::InvalidText)?.to_string()
        }
        ScalarValueView::Signed { value: n, .. } if source == Oid::DATE => {
            Temporal::Date(n.try_into().ok()).iso_text().ok_or(Error::InvalidTemporal)?
        }
        ScalarValueView::Signed { value: n, .. } if matches!(source, Oid::TIMESTAMP | Oid::TIMESTAMPTZ) => {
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

fn convert(
    value: ScalarValue,
    source_type: &SqlType,
    source: Oid,
    result: &SqlType,
) -> Result<ScalarValue, Error> {
    let target = result.builtin().ok_or(Error::InvalidProgram)?;
    let view = value.view(source_type)?;
    match target {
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
            let interval = if input.starts_with('P') {
                pg_interval::Interval::from_iso(input)
            } else if input.starts_with('@') {
                pg_interval::Interval::from_postgres_verbose(input)
            } else {
                pg_interval::Interval::from_postgres(input)
            }
            .map_err(|_| Error::InvalidTemporal)?;
            Ok(text(interval.to_postgres()))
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
        Oid::PG_LSN => {
            let lsn = sql_types::postgres::Lsn::parse(&render_view(view, source)?).ok_or(Error::InvalidText)?;
            Ok(ScalarValue::bigint(lsn.packed()))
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
        Oid::INT2_VECTOR
        | Oid::OID_VECTOR
        | Oid::FLOAT4_ARRAY
        | Oid::FLOAT8_ARRAY
        | Oid::INT4_ARRAY
        | Oid::CHAR_ARRAY
        | Oid::INT2_ARRAY
        | Oid::OID_ARRAY | Oid::REGCLASS_ARRAY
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
        Oid::JSON => {
            let raw = render_view(view, source)?;
            json::validate(raw.as_bytes(), Default::default()).map_err(|_| Error::InvalidText)?;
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
            let mut literal = render_view(view, source)?;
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
                }
                let precision =
                    sql_types::FractionalSecondsPrecision::new(result.typmod().try_into().unwrap_or(6))
                        .ok_or(Error::InvalidTemporal)?;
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
                            | Oid::REGROLE | Oid::REGNAMESPACE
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
        Oid::OID | Oid::REGPROC | Oid::REGPROCEDURE | Oid::REGOPERATOR | Oid::REGTYPE | Oid::REGCLASS | Oid::REGROLE | Oid::REGNAMESPACE | Oid::XID | Oid::CID => {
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
            let mut s = render_view(view, source)?;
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
            ScalarValueView::Text { bytes: b, .. } if b.starts_with(b"\\x") => {
                let mut bytes = vec![];
                for pair in b[2..].chunks(2) {
                    if pair.len() != 2 {
                        return Err(Error::InvalidText);
                    }
                    bytes.push(
                        u8::from_str_radix(std::str::from_utf8(pair).map_err(|_| Error::InvalidText)?, 16)
                            .map_err(|_| Error::InvalidText)?,
                    );
                }
                Ok(ScalarValue::binary(bytes.into()))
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
        Implementation::BooleanOutput => {
            let flag = value.as_i64()?.ok_or(Error::TypeMismatch)? != 0;
            Ok(text(if flag { "t" } else { "f" }.to_owned()))
        }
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
            if source == Oid::REGCLASS_ARRAY && matches!(result.oid(), Oid::TEXT | Oid::VARCHAR | Oid::BPCHAR) =>
        {
            let raw = render_view(view, source)?;
            let mut array = Array::parse(&raw, source).ok_or(Error::InvalidText)?;
            for item in array.elements.iter_mut().flatten() {
                let oid = item.parse::<u32>().map_err(|_| Error::InvalidText)?;
                let label = context.relation_reference.ok_or(Error::MissingInput)?(&ScalarValue::bigint(oid.into()))?;
                *item = render(&label, Oid::TEXT)?;
            }
            convert(text(array.to_string()), &Oid::TEXT.sql_type(), Oid::TEXT, result)
        }
        Implementation::Convert
            if source == Oid::REGCLASS && matches!(result.oid(), Oid::TEXT | Oid::VARCHAR | Oid::BPCHAR) =>
        {
            let label = context.relation_reference.ok_or(Error::MissingInput)?(&value)?;
            convert(label, &Oid::TEXT.sql_type(), Oid::TEXT, result)
        }
        Implementation::Convert | Implementation::IntegerToMoney => {
            convert(value, source_type, source, result)
        }
        Implementation::Identity => Ok(value),
        Implementation::Negate => match view {
            ScalarValueView::Signed { value: n, .. } => convert(
                ScalarValue::bigint(n.checked_neg().ok_or(Error::NegationOverflow)?),
                &Oid::INT8.sql_type(),
                source,
                result,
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
                convert(abs, result, source, result)
            }
        },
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
    let mut escape = std::str::from_utf8(escape).map_err(|_| Error::InvalidText)?.chars();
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
    let mut chars = std::str::from_utf8(pattern).map_err(|_| Error::InvalidText)?.chars();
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
    Ok(text(out))
}

pub fn text_array(elements: Vec<Option<String>>) -> ScalarValue {
    text(Array { lower: 1, elements }.to_string())
}

/// Apply ordered writes to a one-dimensional array. Find the entire range
/// before allocating the result so extending both ends moves old values once.
pub fn assign_array(
    base: &ScalarValue,
    ty: Oid,
    max_bytes: usize,
    changes: impl Iterator<Item = Result<(ScalarValue, ScalarValue), Error>>,
) -> Result<ScalarValue, Error> {
    use sql_error::{Diagnostic, SqlState};
    let element = ty.array_element().ok_or(Error::InvalidProgram)?;
    let mut array = match base.as_bytes()? {
        Some(bytes) => Array::parse(std::str::from_utf8(bytes).map_err(|_| Error::InvalidText)?, ty)
            .ok_or(Error::InvalidText)?,
        None => Array { lower: 1, elements: Vec::new() },
    };
    let mut lower = i64::from(array.lower);
    let mut upper = lower + array.elements.len() as i64 - 1;
    let mut edits = Vec::new();
    for change in changes {
        let (index, value) = change?;
        let index = index.as_i64()?.ok_or_else(|| Error::Function(Box::new(Diagnostic::error(
            SqlState::NULL_VALUE_NOT_ALLOWED, "array subscript in assignment must not be null",
        ))))?;
        if upper < lower {
            (lower, upper) = (index, index);
        } else {
            lower = lower.min(index);
            upper = upper.max(index);
        }
        let text = (!value.is_null()).then(|| render(&value, element)).transpose()?;
        edits.push((index, text));
    }
    // The PostgreSQL array limit is MaxAllocSize divided by sizeof(Datum).
    const MAX_ITEMS: i64 = ((1 << 30) - 1) / 8;
    let count = upper - lower + 1;
    if count > MAX_ITEMS {
        return Err(Error::Function(Box::new(Diagnostic::error(SqlState::PROGRAM_LIMIT_EXCEEDED,
            format!("array size exceeds the maximum allowed ({MAX_ITEMS})")))));
    }
    if upper >= i64::from(i32::MAX) {
        return Err(Error::Function(Box::new(Diagnostic::error(SqlState::PROGRAM_LIMIT_EXCEEDED,
            format!("array lower bound is too large: {lower}")))));
    }
    let count = count as usize;
    // Every unassigned gap requires at least the four bytes of NULL.
    if count.saturating_sub(array.elements.len() + edits.len()) > max_bytes / 4 {
        return Err(Error::ProgramLimit);
    }
    let prefix = if array.elements.is_empty() { 0 } else {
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

pub(super) fn array(
    op: super::BinaryOp,
    left: &ScalarValue,
    right: &ScalarValue,
) -> Result<ScalarValue, Error> {
    use super::BinaryOp::*;
    let Some(bytes) = left.as_bytes()? else { return Err(Error::TypeMismatch) };
    let literal = std::str::from_utf8(bytes).map_err(|_| Error::InvalidText)?;
    let ty = match op {
        ArrayElement(ty) | ArrayConcat(ty) | ArrayRemove(ty) | ArrayPredicate(ty, _) => ty,
        ArrayMember(ty) | ArrayLength(ty) | ArrayUpper(ty) | ArrayToString(ty) => ty,
        _ => return Err(Error::InvalidProgram),
    };
    let mut array = Array::parse(literal, ty).ok_or(Error::InvalidText)?;
    if matches!(op, ArrayRemove(_)) {
        let element = ty.array_element().ok_or(Error::InvalidProgram)?;
        let needle = (!right.is_null()).then(|| render(right, element)).transpose()?;
        // The array parser and scalar renderer normalize element values.
        // Floating point equality additionally treats both zeros as equal.
        array.elements.retain(|value| match (value, &needle) {
            (Some(a), Some(b)) if matches!(element, Oid::FLOAT4 | Oid::FLOAT8) =>
                a != b && a.parse::<f64>().ok() != b.parse::<f64>().ok(),
            _ => *value != needle,
        });
        return Ok(text(array.to_string()));
    }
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
                Some(Oid::INT2 | Oid::INT4 | Oid::OID | Oid::REGCLASS) => {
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
        (ArrayMember(_), _, _) => {
            if values.is_empty() {
                return Ok(ScalarValue::bigint(0));
            }
            if right.is_null() {
                return Ok(ScalarValue::NULL);
            }
            let needle = if let Ok(Some(bytes)) = right.as_bytes() {
                std::str::from_utf8(bytes).map_err(|_| Error::InvalidText)?.to_owned()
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
        }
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
}

/// Integer numeric templates: optional digit (9), forced digit (0), commas
/// and fill mode. Leave other templates unsupported until they can be evaluated.
pub(super) fn format_integer(value: &ScalarValue, template: &ScalarValue) -> Result<ScalarValue, Error> {
    let (Some(n), Some(bytes)) = (value.as_i64()?, template.as_bytes()?) else {
        return Err(Error::TypeMismatch);
    };
    let pattern = std::str::from_utf8(bytes).map_err(|_| Error::InvalidText)?;
    let fill = pattern.get(..2).is_some_and(|prefix| prefix.eq_ignore_ascii_case("FM"));
    let pattern = if fill { &pattern[2..] } else { pattern };
    let slots = pattern.bytes().filter(|ch| matches!(ch, b'0' | b'9')).count();
    if slots == 0 || !pattern.bytes().all(|ch| matches!(ch, b'0' | b'9' | b',')) {
        return Err(Error::InvalidText);
    }
    let digits = n.unsigned_abs().to_string();
    let overflow = digits.len() > slots;
    let mut remaining = slots;
    let mut result = String::with_capacity(pattern.len() + 1);
    let mut started = false;
    for ch in pattern.bytes() {
        if ch == b',' {
            if started {
                result.push(',');
            } else if !fill {
                result.push(' ');
            }
            continue;
        }
        if !started && (remaining <= digits.len() || ch == b'0') {
            started = true;
            if n < 0 {
                result.push('-');
            } else if !fill {
                result.push(' ');
            }
        }
        if started {
            let digit = if overflow {
                '#'
            } else if remaining > digits.len() {
                '0'
            } else {
                digits.as_bytes()[digits.len() - remaining] as char
            };
            result.push(digit);
        } else if !fill {
            result.push(' ');
        }
        remaining -= 1;
    }
    Ok(text(result))
}
