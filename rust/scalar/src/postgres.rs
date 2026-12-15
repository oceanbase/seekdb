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
use sql_types::postgres::{Builtin, TypeRef};
use sql_types::{CollationCoercibility, SqlType, TextCollation, TextType};

fn text(value: String) -> Value {
    Value::Text(
        value.into_bytes().into(),
        TextType::utf8mb4(TextCollation::Utf8mb4Bin, CollationCoercibility::Coercible),
    )
}

fn render(value: &Value, source: Builtin) -> Result<String, Error> {
    Ok(match value {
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
        Value::Text(bytes, _) => std::str::from_utf8(bytes)
            .map_err(|_| Error::InvalidText)?
            .into(),
        Value::Binary(bytes) => {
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

fn convert(value: Value, source: Builtin, target: Builtin, modifier: i32) -> Result<Value, Error> {
    use Builtin::*;
    match target {
        Bool => boolean(&value),
        Int2 | Int4 | Int8 => {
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
                Value::Signed(n) if matches!(source, Oid | Regproc | Regtype) && target == Int4 => {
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
        Oid | Regproc | Regtype => {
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
) -> Result<Value, Error> {
    if let Implementation::TypeOfValue(ty) = function {
        return Ok(Value::Signed(ty.oid().into()));
    }
    if value.is_null() {
        return Ok(value);
    }
    let target = result.builtin().ok_or(Error::InvalidProgram)?;
    match function {
        Implementation::Convert => convert(value, source, target, result.typmod),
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
