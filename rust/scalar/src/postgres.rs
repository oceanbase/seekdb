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
use super::{cast_integer, Error, OverflowPolicy, Value};
use sql_decimal::{Decimal, DecimalType, MAX_PRECISION, MAX_SCALE};
use sql_types::postgres::routines::{Arithmetic, Implementation};
use sql_types::postgres::{Array, Builtin, TypeRef};
use sql_types::{CollationCoercibility, SqlType, TextCollation, TextType};

pub(super) fn text(value: String) -> Value {
    Value::Text(
        value.into_bytes().into(),
        TextType::utf8mb4(TextCollation::Utf8mb4Bin, CollationCoercibility::Coercible),
    )
}

fn bytea_text(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut s = String::from("\\x");
    for b in bytes {
        write!(s, "{b:02x}").unwrap();
    }
    s
}

/// PostgreSQL clips individual fields of a failing tuple at a UTF-8
/// boundary. Avoid formatting an entire large text or bytea just to clip it.
pub fn diagnostic_value(value: &Value, source: Builtin) -> Result<String, Error> {
    const LIMIT: usize = 64;
    let mut text = match value {
        Value::Null => "null".to_owned(),
        Value::Signed(n) if source == Builtin::Bool => {
            if *n == 0 { "f" } else { "t" }.to_owned()
        }
        Value::Text(bytes, _) => {
            let s = std::str::from_utf8(bytes).map_err(|_| Error::InvalidText)?;
            if s.len() > LIMIT {
                return Ok(format!("{}...", &s[..s.floor_char_boundary(LIMIT)]));
            }
            s.to_owned()
        }
        Value::Binary(bytes) => bytea_text(&bytes[..bytes.len().min(LIMIT / 2)]),
        _ => render(value, source)?,
    };
    if text.len() > LIMIT {
        text.truncate(text.floor_char_boundary(LIMIT));
        text.push_str("...");
    }
    Ok(text)
}

pub fn render(value: &Value, source: Builtin) -> Result<String, Error> {
    Ok(match value {
        Value::Signed(n) if source == Builtin::Money => sql_types::postgres::Money(*n).to_string(),
        Value::Signed(n) if source == Builtin::Tid => {
            sql_types::postgres::TupleId::unpack(*n).ok_or(Error::InvalidText)?.to_string()
        }
        Value::Signed(n) if source == Builtin::Regproc => {
            sql_types::postgres::routines::procedure_label(sql_types::postgres::Oid(*n as u32))
                .into_owned()
        }
        Value::Signed(0) if source == Builtin::Regtype => "-".into(),
        Value::Signed(n) if source == Builtin::Regtype => {
            Builtin::from_oid(sql_types::postgres::Oid(*n as u32))
                .map_or_else(|| n.to_string(), |ty| ty.display_name().into())
        }
        Value::Signed(n) if source == Builtin::Bool => (*n != 0).to_string(),
        Value::Signed(n) => n.to_string(),
        Value::Unsigned(n) => n.to_string(),
        Value::Float32(n) => n.to_string(),
        Value::Float64(n) => n.to_string(),
        Value::Decimal(n) => n.to_sql_text(),
        Value::Temporal(t) => t.iso_text().ok_or(Error::InvalidTemporal)?,
        Value::Text(bytes, _) => std::str::from_utf8(bytes)
            .map_err(|_| Error::InvalidText)?
            .into(),
        Value::EnumSetInner(value) if value.kind == sql_types::EnumSetKind::Enum =>
            std::str::from_utf8(&value.label).map_err(|_| Error::InvalidText)?.to_owned(),
        Value::Binary(bytes) => bytea_text(bytes),
        _ => return Err(Error::TypeMismatch),
    })
}

fn boolean(value: &Value) -> Result<Value, Error> {
    let flag = match value {
        Value::Signed(n) => *n != 0,
        Value::Text(bytes, _) => {
            let s = std::str::from_utf8(bytes).map_err(|_| Error::InvalidText)?;
            sql_types::postgres::parse_boolean(s).ok_or(Error::InvalidText)?
        }
        _ => return Err(Error::TypeMismatch),
    };
    Ok(Value::Signed(flag.into()))
}

pub fn input(value: String, target: Builtin, modifier: i32) -> Result<Value, Error> {
    convert(text(value), Builtin::Text, target, modifier)
}

pub(super) fn convert(
    value: Value,
    source: Builtin,
    target: Builtin,
    modifier: i32,
) -> Result<Value, Error> {
    use Builtin::*;
    match target {
        Date | Timestamp | TimestampTz => {
            if matches!(&value, Value::Text(bytes, _) if bytes.trim_ascii().eq_ignore_ascii_case(b"epoch")) {
                return Ok(Value::Temporal(if target == Date {
                    row_data::Temporal::Date(Some(0))
                } else {
                    row_data::Temporal::DateTime(Some(0))
                }));
            }
            let mut context = super::EvalContext::default();
            context.assignment_mode.strict = true;
            context.assignment_mode.reject_zero_dates = true;
            let ty = if target == Timestamp && modifier >= 0 {
                let precision = sql_types::FractionalSecondsPrecision::new(modifier as u64)
                    .ok_or(Error::InvalidTemporal)?;
                SqlType::Temporal(sql_types::TemporalType::DateTime(precision))
            } else {
                target.value_type()
            };
            super::assignment::apply(value, ty, context)
        }
        Bool => boolean(&value),
        Inet | Cidr => {
            let network = sql_types::postgres::Network::parse(&render(&value, source)?, target == Cidr)
                .ok_or(Error::InvalidText)?;
            Ok(text(network.to_string()))
        }
        Lseg | Box2D | Path | Polygon => {
            let geometry = sql_types::postgres::Geometry::parse(&render(&value, source)?, target)
                .map_err(|err| match err {
                    sql_types::postgres::PointError::Syntax => Error::InvalidText,
                    sql_types::postgres::PointError::Range => Error::FloatOutOfRange,
                })?;
            Ok(text(geometry.to_string()))
        }
        Interval => {
            let input = render(&value, source)?;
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
            }.map_err(|_| Error::InvalidTemporal)?;
            Ok(text(interval.to_postgres()))
        }
        Point => {
            let point = sql_types::postgres::Point::parse(&render(&value, source)?)
                .map_err(|e| match e {
                    sql_types::postgres::PointError::Syntax => Error::InvalidText,
                    sql_types::postgres::PointError::Range => Error::FloatOutOfRange,
                })?;
            Ok(text(point.to_string()))
        }
        Money => {
            if let Value::Signed(n) = value {
                return if source == Money {
                    Ok(value)
                } else {
                    n.checked_mul(100).map(Value::Signed).ok_or(Error::IntegerDomainOutOfRange)
                };
            }
            let input = render(&value, source)?;
            sql_types::postgres::Money::parse(&input)
                .map(|n| Value::Signed(n.0)).ok_or(Error::InvalidText)
        }
        Int2 | Int4 | Int8 | Xid8 => {
            let SqlType::Integer(integer) = target.value_type() else {
                unreachable!()
            };
            let v = match value {
                Value::Binary(bytes) => {
                    if bytes.len() > target.len_bytes() as usize {
                        return Err(Error::IntegerDomainOutOfRange);
                    }
                    let mut data = [0; 8];
                    data[8 - bytes.len()..].copy_from_slice(&bytes);
                    Value::Signed(match target {
                        Int2 => i64::from(i64::from_be_bytes(data) as i16),
                        Int4 => i64::from(i64::from_be_bytes(data) as i32),
                        _ => i64::from_be_bytes(data),
                    })
                }
                Value::Signed(n) if matches!(source, Oid | Regproc | Regprocedure | Regoperator | Regtype | Regclass | Regnamespace) && target == Int4 => {
                    Value::Signed(n as i32 as i64)
                }
                Value::Text(ref s, _) if source == Char => {
                    Value::Signed(i64::from(s.first().copied().unwrap_or(0) as i8))
                }
                Value::Float32(n) => Value::Float32(n.round_ties_even()),
                Value::Float64(n) => Value::Float64(n.round_ties_even()),
                other => other,
            };
            cast_integer(integer, &v, OverflowPolicy::Error)
        }
        Tid => {
            let id = sql_types::postgres::TupleId::parse(&render(&value, source)?)
                .ok_or(Error::InvalidText)?;
            Ok(Value::Signed(id.packed()))
        }
        Xid if source == Xid8 => match value {
            Value::Signed(n) => Ok(Value::Signed(i64::from(n as u32))),
            _ => Err(Error::TypeMismatch),
        },
        Oid | Regproc | Regprocedure | Regoperator | Regclass | Regtype | Regnamespace | Xid | Cid => {
            if let Value::Signed(n) = value {
                if !(i64::from(i32::MIN)..=i64::from(u32::MAX)).contains(&n) {
                    return Err(Error::IntegerDomainOutOfRange);
                }
                return Ok(Value::Signed(i64::from(n as u32)));
            }
            if target == Regtype {
                let name = render(&value, source)?;
                if let Some(ty) = Builtin::ALL
                    .iter()
                    .find(|ty| ty.name() == name || ty.display_name() == name)
                {
                    return Ok(Value::Signed(ty.oid().into()));
                }
            }
            let n = render(&value, source)?
                .trim()
                .parse::<i64>()
                .map_err(|_| Error::InvalidText)?;
            if !(i64::from(i32::MIN)..=i64::from(u32::MAX)).contains(&n) {
                return Err(Error::IntegerDomainOutOfRange);
            }
            Ok(Value::Signed(i64::from(n as u32)))
        }
        Int2Vector | OidVector | Float4Array | Float8Array | Int4Array | CharArray | Int2Array | OidArray | TextArray => {
            let input = render(&value, source)?;
            let ty = if source == Int2Vector && target == Int2Array { source } else { target };
            let array = Array::parse(&input,ty).ok_or(Error::InvalidText)?;
            if matches!(target, Int2Vector | OidVector) {
                Ok(text(array.elements.into_iter().flatten().collect::<Vec<_>>().join(" ")))
            } else {
                Ok(text(array.to_string()))
            }
        }
        Json => {
            let raw = render(&value, source)?;
            json::validate(raw.as_bytes(), Default::default()).map_err(|_| Error::InvalidText)?;
            // PostgreSQL json retains the original whitespace and duplicate keys.
            Ok(text(raw))
        }
        Text | Name | Varchar | Bpchar | Char => {
            let mut s = render(&value, source)?;
            if source == Bpchar && target != Bpchar {
                s.truncate(s.trim_end_matches(' ').len());
            }
            if target == Name {
                let mut end = s.len().min(63);
                while !s.is_char_boundary(end) {
                    end -= 1;
                }
                s.truncate(end);
            } else if target == Char {
                if let Value::Signed(n) = value {
                    s = char::from(
                        i8::try_from(n).map_err(|_| Error::IntegerDomainOutOfRange)? as u8
                    )
                    .to_string();
                } else {
                    s = s.chars().take(1).collect();
                }
            } else if modifier >= 4 {
                let width = (modifier - 4) as usize;
                if let Some((i, _)) = s.char_indices().nth(width) {
                    s.truncate(i);
                }
                if target == Bpchar {
                    s.extend(std::iter::repeat_n(' ', width - s.chars().count()));
                }
            }
            Ok(text(s))
        }
        Bytea => match value {
            Value::Signed(n) if matches!(source, Int2 | Int4 | Int8) => Ok(Value::Binary(
                n.to_be_bytes()[8 - source.len_bytes() as usize..].into(),
            )),
            Value::Text(b, _) if b.starts_with(b"\\x") => {
                let mut bytes = vec![];
                for pair in b[2..].chunks(2) {
                    if pair.len() != 2 {
                        return Err(Error::InvalidText);
                    }
                    bytes.push(
                        u8::from_str_radix(
                            std::str::from_utf8(pair).map_err(|_| Error::InvalidText)?,
                            16,
                        )
                        .map_err(|_| Error::InvalidText)?,
                    );
                }
                Ok(Value::Binary(bytes.into()))
            }
            Value::Binary(b) | Value::Text(b, _) => Ok(Value::Binary(b)),
            _ => Err(Error::TypeMismatch),
        },
        Numeric => {
            let mut number = match value {
                Value::Signed(n) => Decimal::from_integer(n.into()),
                Value::Decimal(n) => (*n).clone(),
                _ => Decimal::from_sql_text(render(&value, source)?.trim().as_bytes()).map_err(
                    |e| {
                        if e == sql_decimal::DecimalError::InvalidLiteral {
                            Error::InvalidText
                        } else {
                            Error::Decimal(e)
                        }
                    },
                )?,
            };
            if modifier >= 4 {
                let size = modifier - 4;
                number = number
                    .cast(DecimalType::new((size >> 16) as u8, size as u8).map_err(Error::Decimal)?)
                    .map_err(Error::Decimal)?;
            }
            Ok(Value::Decimal(number.into()))
        }
        Float4 | Float8 => {
            if let (Value::Float32(n), Float8) = (&value, target) {
                return Ok(Value::Float64(f64::from(*n)));
            }
            let s = render(&value, source)?;
            let n = s.trim().parse::<f64>().map_err(|_| Error::InvalidText)?;
            if target == Float4 {
                if n.is_finite() && !(n as f32).is_finite() {
                    return Err(Error::FloatOutOfRange);
                }
                Ok(Value::Float32(n as f32))
            } else {
                Ok(Value::Float64(n))
            }
        }
        _ => Err(Error::TypeMismatch),
    }
}

pub(super) fn quantize(op: Implementation, n: &Decimal, places: i64) -> Result<Value, Error> {
    let scale = u8::try_from(places.max(0)).map_err(|_| Error::IntegerDomainOutOfRange)?;
    let ty = DecimalType::new(MAX_PRECISION, scale).map_err(Error::Decimal)?;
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
                whole.add(
                    &Decimal::from_integer(if n.is_negative() { -1 } else { 1 }),
                    ty,
                )
            }
        }
        _ => return Err(Error::TypeMismatch),
    }
    .map_err(Error::Decimal)?;
    Ok(Value::Decimal(value.into()))
}

pub(super) fn unary(
    function: Implementation,
    source: Builtin,
    result: TypeRef,
    value: Value,
    context: super::EvalContext<'_>,
) -> Result<Value, Error> {
    if let Implementation::TypeOfValue(ty) = function {
        return Ok(Value::Signed(ty.into()));
    }
    if value.is_null() {
        return Ok(value);
    }
    let target = result.builtin().ok_or(Error::InvalidProgram)?;
    match function {
        Implementation::NextValue => {
            let Value::Signed(id) = value else { return Err(Error::TypeMismatch); };
            let id = sql_types::postgres::Oid::try_from(id).map_err(|_| Error::InvalidText)?;
            context.next_value.ok_or(Error::MissingInput)?(id).map(Value::Signed)
        }
        Implementation::Convert | Implementation::RelationOid
            if target == Builtin::Regclass && matches!(value, Value::Text(..)) =>
        {
            context.relation_reference.ok_or(Error::MissingInput)?(&value)
        }
        Implementation::Convert if source == Builtin::Regclass && matches!(target, Builtin::Text | Builtin::Varchar | Builtin::Bpchar) => {
            let label = context.relation_reference.ok_or(Error::MissingInput)?(&value)?;
            convert(label, Builtin::Text, target, result.typmod)
        }
        Implementation::Convert | Implementation::IntegerToMoney => convert(value, source, target, result.typmod),
        Implementation::Identity => Ok(value),
        Implementation::Negate => match value {
            Value::Signed(n) => convert(
                Value::Signed(n.checked_neg().ok_or(Error::NegationOverflow)?),
                source,
                target,
                -1,
            ),
            Value::Float32(n) => Ok(Value::Float32(-n)),
            Value::Float64(n) => Ok(Value::Float64(-n)),
            Value::Decimal(n) => Ok(Value::Decimal(
                Decimal::from_coefficient(-n.coefficient(), n.exact_type())
                    .map_err(Error::Decimal)?
                    .into(),
            )),
            _ => Err(Error::TypeMismatch),
        },
        Implementation::Round
        | Implementation::Trunc
        | Implementation::Sign
        | Implementation::Ceil
        | Implementation::Floor => match value {
            Value::Decimal(n) => quantize(function, &n, 0),
            Value::Float64(n) => Ok(Value::Float64(match function {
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
        Implementation::Abs => match value {
            Value::Float32(n) => Ok(Value::Float32(n.abs())),
            Value::Float64(n) => Ok(Value::Float64(n.abs())),
            Value::Decimal(n) => Ok(Value::Decimal(
                n.absolute(n.exact_type()).map_err(Error::Decimal)?.into(),
            )),
            _ => {
                let abs = super::numeric_function(value, target.value_type(), None)?;
                convert(abs, target, target, -1)
            }
        },
        Implementation::Length | Implementation::Octets => {
            let len = match &value {
                Value::Binary(b) => b.len(),
                Value::Text(b, _) if function == Implementation::Octets => b.len(),
                Value::Text(b, _) => {
                    let s = std::str::from_utf8(b).map_err(|_| Error::InvalidText)?;
                    if source == Builtin::Bpchar {
                        s.trim_end_matches(' ')
                    } else {
                        s
                    }
                    .chars()
                    .count()
                }
                _ => return Err(Error::TypeMismatch),
            };
            Ok(Value::Signed(len as i64))
        }
        Implementation::QuoteIdent => {
            Ok(text(sql_types::postgres::identifier::quote(render(&value, source)?.to_string())))
        }
        Implementation::Lower | Implementation::Upper => {
            let s = render(&value, source)?;
            Ok(text(if function == Implementation::Lower {
                s.to_lowercase()
            } else {
                s.to_uppercase()
            }))
        }
        _ => Err(Error::InvalidProgram),
    }
}

pub(super) fn numeric(op: Arithmetic, left: &Value, right: &Value) -> Result<Value, Error> {
    use Arithmetic::*;
    let (Value::Decimal(l), Value::Decimal(r)) = (left, right) else {
        return Err(Error::TypeMismatch);
    };
    if matches!(op, Divide | Modulo) && r.is_zero() {
        return Err(Error::DivisionByZero);
    }
    let scale = match op {
        Multiply => l.scale() + r.scale(),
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
            digits.max(l.scale()).max(r.scale())
        }
        _ => l.scale().max(r.scale()),
    };
    let ty = DecimalType::new(MAX_PRECISION, scale.min(MAX_SCALE)).map_err(Error::Decimal)?;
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
    Ok(Value::Decimal(n.map_err(Error::Decimal)?.into()))
}

/// Translate LIKE wildcards only. Literal regex metacharacters and
/// escaped wildcards must remain literal, including in bound patterns.
pub(super) fn like_pattern(pattern: &Value, escape: &Value) -> Result<Value, Error> {
    let (Value::Text(pattern, _), Value::Text(escape, _)) = (pattern, escape) else {
        return Err(Error::TypeMismatch);
    };
    let mut escape = std::str::from_utf8(escape).map_err(|_| Error::InvalidText)?.chars();
    let marker = escape.next();
    let invalid = || Error::Function(Box::new(sql_error::Diagnostic::error(
        sql_error::SqlState::INVALID_ESCAPE_SEQUENCE, "invalid escape sequence"
    )));
    if escape.next().is_some() { return Err(invalid()); }
    let mut chars = std::str::from_utf8(pattern).map_err(|_| Error::InvalidText)?.chars();
    let mut out = String::from(r"\A");
    while let Some(c) = chars.next() {
        let literal = match c {
            c if Some(c) == marker => chars.next().ok_or_else(invalid)?,
            '%' => { out.push_str(".*"); continue; }
            '_' => { out.push('.'); continue; }
            c => c,
        };
        out.push_str(&regex::escape(literal.encode_utf8(&mut [0; 4])));
    }
    out.push_str(r"\z");
    Ok(text(out))
}

pub fn text_array(elements: Vec<Option<String>>) -> Value {
    text(Array { lower: 1, elements }.to_string())
}

pub(super) fn array(op: super::BinaryOp, left: &Value, right: &Value) -> Result<Value, Error> {
    use super::BinaryOp::*;
    let Value::Text(bytes, _) = left else { return Err(Error::TypeMismatch) };
    let literal = std::str::from_utf8(bytes).map_err(|_| Error::InvalidText)?;
    let ty = match op {
        ArrayElement(ty) | ArrayConcat(ty) | ArrayPredicate(ty, _) => ty,
        ArrayMember(ty) | ArrayLength(ty) | ArrayUpper(ty) | ArrayToString(ty) => ty,
        _ => return Err(Error::InvalidProgram),
    };
    let array = Array::parse(literal, ty).ok_or(Error::InvalidText)?;
    let values = array.elements;
    match (op, right) {
        (ArrayElement(_), Value::Signed(index)) => {
            let Some(offset) = index.checked_sub(i64::from(array.lower)).and_then(|n| usize::try_from(n).ok()) else {
                return Ok(Value::Null);
            };
            let Some(Some(value)) = values.get(offset) else { return Ok(Value::Null) };
            match ty.array_element() {
                Some(Builtin::Float4) => Ok(Value::Float32(value.parse().map_err(|_| Error::InvalidText)?)),
                Some(Builtin::Float8) => Ok(Value::Float64(value.parse().map_err(|_| Error::InvalidText)?)),
                Some(Builtin::Int2 | Builtin::Int4 | Builtin::Oid) =>
                    Ok(Value::Signed(value.parse().map_err(|_| Error::InvalidText)?)),
                _ => Ok(text(value.clone())),
            }
        }
        (ArrayPredicate(_, predicate), Value::Text(rhs, _)) => {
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
                Contains | ContainedBy => needles.iter().all(|item|
                    item.as_ref().is_some_and(|value| set.contains(value))),
            };
            Ok(Value::Signed(found.into()))
        }
        (ArrayConcat(_), Value::Text(rhs, _)) => {
            let rhs = std::str::from_utf8(rhs).map_err(|_| Error::InvalidText)?;
            let mut result = Array::parse(rhs, ty).ok_or(Error::InvalidText)?;
            if !values.is_empty() {
                result.lower = array.lower;
                result.elements.splice(0..0, values);
            }
            Ok(text(result.to_string()))
        }
        (ArrayMember(_), _) => {
            if values.is_empty() { return Ok(Value::Signed(0)); }
            if right.is_null() { return Ok(Value::Null); }
            let needle = render(right, Builtin::Text)?;
            if values.iter().flatten().any(|item| item == &needle) { Ok(Value::Signed(1)) }
            else if values.iter().any(Option::is_none) { Ok(Value::Null) }
            else { Ok(Value::Signed(0)) }
        }
        (ArrayUpper(_), Value::Signed(1)) if !values.is_empty() =>
            Ok(Value::Signed(i64::from(array.lower) + values.len() as i64 - 1)),
        (ArrayLength(_), Value::Signed(1)) if !values.is_empty() => Ok(Value::Signed(values.len() as i64)),
        (ArrayLength(_) | ArrayUpper(_), _) => Ok(Value::Null),
        (ArrayToString(_), Value::Text(separator,_)) => {
            let separator = std::str::from_utf8(separator).map_err(|_| Error::InvalidText)?;
            Ok(text(values.into_iter().flatten().collect::<Vec<_>>().join(separator)))
        }
        _ => Err(Error::TypeMismatch),
    }
}

/// Integer numeric templates: optional digit (9), forced digit (0), commas
/// and fill mode. Leave other templates unsupported until they can be evaluated.
pub(super) fn format_integer(value: &Value, template: &Value) -> Result<Value, Error> {
    let (Value::Signed(n), Value::Text(bytes, _)) = (value, template) else {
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
            if *n < 0 {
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
