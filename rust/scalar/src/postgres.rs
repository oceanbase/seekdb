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
use charset::{CharacterSet, TextCollation};
use sql_types::postgres::routines::{Arithmetic, Implementation};
use sql_types::postgres::Oid;
use sql_types::SqlType;
use values::decimal::{Decimal, DecimalError, MAX_PRECISION, MAX_SCALE};

fn text(value: String, result: &SqlType) -> Result<ScalarValue, Error> {
    let rule = result.text_collation().ok_or(Error::TypeMismatch)?;
    let bytes = if rule.charset() == CharacterSet::Utf8mb4 {
        value.into_bytes()
    } else {
        CharacterSet::Utf8mb4
            .convert_to(rule.charset(), value.as_bytes())
            .map_err(|_| Error::InvalidText)?
            .into_owned()
    };
    ScalarValue::text(bytes.into(), rule).map_err(|_| Error::InvalidText)
}

fn decimal_type(precision: u8, scale: u8) -> Result<SqlType, Error> {
    SqlType::decimal(precision, scale).map_err(|_| Error::Decimal(DecimalError::OutOfRange))
}

fn render(value: ScalarValueView<'_>, source: Oid) -> Result<String, Error> {
    Ok(match value {
        ScalarValueView::Signed { value: n, .. } if source == Oid::REGPROC => {
            sql_types::postgres::routines::procedure_label(Oid(n as u32)).into_owned()
        }
        ScalarValueView::Signed { value: 0, .. } if source == Oid::REGTYPE => "-".into(),
        ScalarValueView::Signed { value: n, .. } if source == Oid::REGTYPE => {
            Oid(n as u32).as_builtin()
                .map_or_else(|| n.to_string(), |ty| ty.display_name().into())
        }
        ScalarValueView::Signed { value: n, .. } if source == Oid::BOOL => (n != 0).to_string(),
        ScalarValueView::Signed { value: n, .. } => n.to_string(),
        ScalarValueView::Float32 { value: n, .. } => n.to_string(),
        ScalarValueView::Float64 { value: n, .. } => n.to_string(),
        ScalarValueView::Decimal { value: n, .. } => n.to_sql_text(),
        ScalarValueView::Text { bytes, collation, .. } => collation.charset()
            .decode(bytes)
            .map_err(|_| Error::InvalidText)?
            .into_owned(),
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
        ScalarValueView::Text { bytes, collation, .. } => {
            let s = collation.charset().decode(bytes).map_err(|_| Error::InvalidText)?;
            sql_types::postgres::parse_boolean(&s).ok_or(Error::InvalidText)?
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
        Oid::BOOL => boolean(view),
        Oid::INT2 | Oid::INT4 | Oid::INT8 => {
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
                    if matches!(source, Oid::OID | Oid::REGPROC | Oid::REGTYPE)
                        && target == Oid::INT4 =>
                {
                    ScalarValueView::signed_with_type(&bigint, n as i32 as i64)?
                }
                ScalarValueView::Text { bytes: s, .. } if source == Oid::CHAR => {
                    let signed = i64::from(s.first().copied().unwrap_or(0) as i8);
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
        Oid::OID | Oid::REGPROC | Oid::REGTYPE => {
            if let ScalarValueView::Signed { value: n, .. } = view {
                if !(i64::from(i32::MIN)..=i64::from(u32::MAX)).contains(&n) {
                    return Err(Error::IntegerDomainOutOfRange);
                }
                return Ok(ScalarValue::bigint(i64::from(n as u32)));
            }
            if target == Oid::REGTYPE {
                let name = render(view, source)?;
                if let Some(ty) = Oid::BUILTINS
                    .iter()
                    .find(|ty| ty.name() == name || ty.display_name() == name)
                {
                    return Ok(ScalarValue::bigint((*ty).into()));
                }
            }
            let n = render(view, source)?
                .trim()
                .parse::<i64>()
                .map_err(|_| Error::InvalidText)?;
            if !(i64::from(i32::MIN)..=i64::from(u32::MAX)).contains(&n) {
                return Err(Error::IntegerDomainOutOfRange);
            }
            Ok(ScalarValue::bigint(i64::from(n as u32)))
        }
        Oid::TEXT | Oid::NAME | Oid::VARCHAR | Oid::BPCHAR | Oid::CHAR => {
            let mut s = render(view, source)?;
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
                    s = char::from(
                        i8::try_from(n).map_err(|_| Error::IntegerDomainOutOfRange)? as u8
                    )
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
            text(s, result)
        }
        Oid::BYTEA => match view {
            ScalarValueView::Signed { value: n, .. } if matches!(source, Oid::INT2 | Oid::INT4 | Oid::INT8) => Ok(
                ScalarValue::binary(n.to_be_bytes()[8 - source.len_bytes() as usize..].into()),
            ),
            ScalarValueView::Text { bytes: b, .. } if b.starts_with(b"\\x") => {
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
                ScalarValueView::Signed { .. }
                | ScalarValueView::Decimal { .. } => super::decimal_operand(view)?.cast(result),
                _ => Decimal::parse_literal(render(view, source)?.trim().as_bytes(), result),
            }.map_err(|e| match e {
                DecimalError::InvalidLiteral => Error::InvalidText,
                _ => Error::Decimal(e),
            })?;
            Ok(ScalarValue::decimal_with_type(result, number)?)
        }
        Oid::FLOAT4 | Oid::FLOAT8 => {
            if let (ScalarValueView::Float32 { value: n, .. }, Oid::FLOAT8) = (view, target)
            {
                return Ok(ScalarValue::double(f64::from(n)));
            }
            let s = render(view, source)?;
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
                whole.add(
                    &Decimal::from_integer(if n.is_negative() { -1 } else { 1 }),
                    ty,
                )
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
        Implementation::Convert => convert(value, source_type, source, result),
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
                let number = Decimal::from_coefficient(
                    -n.coefficient(), &decimal_type(MAX_PRECISION, n.scale())?,
                ).map_err(Error::Decimal)?;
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
                ScalarValueView::Text { bytes: b, .. } if function == Implementation::Octets => {
                    b.len()
                }
                ScalarValueView::Text { bytes, collation, .. } => {
                    let charset = collation.charset();
                    let bytes = if source == Oid::BPCHAR {
                        charset.trim_end_spaces(bytes)
                    } else {
                        bytes
                    };
                    charset.char_count(bytes).map_err(|_| Error::InvalidText)?
                }
                _ => return Err(Error::TypeMismatch),
            };
            Ok(ScalarValue::bigint(len as i64))
        }
        Implementation::Reverse => match view {
            ScalarValueView::Text { bytes, collation, .. } => {
                let mut reversed = vec![0; bytes.len()];
                let mut remaining = bytes;
                for width in collation.charset().char_widths(bytes) {
                    let width = width.map_err(|_| Error::InvalidText)?;
                    let (character, rest) = remaining.split_at(width);
                    // The bytes after this character precede it in the result.
                    reversed[rest.len()..remaining.len()].copy_from_slice(character);
                    remaining = rest;
                }
                return Ok(ScalarValue::from_bytes(result, &reversed)?);
            }
            ScalarValueView::Binary { .. } => {
                let mut bytes = value.into_bytes()?;
                std::sync::Arc::make_mut(&mut bytes).reverse();
                Ok(ScalarValue::binary(bytes))
            }
            _ => Err(Error::TypeMismatch),
        },
        Implementation::Lower | Implementation::Upper => {
            let mut s = render(view, source)?;
            if result.text_collation() == Some(TextCollation::Latin1C) {
                if function == Implementation::Lower {
                    s.make_ascii_lowercase();
                } else {
                    s.make_ascii_uppercase();
                }
            } else if function == Implementation::Lower {
                s = s.to_lowercase();
            } else {
                s = s.to_uppercase();
            }
            text(s, result)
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
    let (
        ScalarValueView::Decimal { value: l, .. },
        ScalarValueView::Decimal { value: r, .. },
    ) = (left, right) else {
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
