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

fn append_text(result: &mut String, bytes: &[u8], source: Oid) -> Result<(), Error> {
    if source == Oid::CHAR {
        let [byte] = bytes else { return Err(Error::TypeMismatch) };
        values::write_postgres_char(result, *byte).map_err(|_| Error::InvalidProgram)?;
    } else {
        result.push_str(std::str::from_utf8(bytes).map_err(|_| Error::InvalidText)?);
    }
    Ok(())
}

fn render(context: crate::EvalContext<'_>, value: ScalarValueView<'_>, source: Oid) -> Result<String, Error> {
    Ok(match value {
        ScalarValueView::Signed { value: n, .. } if source == Oid::REGPROC => {
            context.procedure_labels.ok_or(Error::InvalidProgram)?.label(Oid(n as u32)).into_owned()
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
        ScalarValueView::Text { bytes, .. } => {
            let mut result = String::new();
            append_text(&mut result, bytes, source)?;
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
        _ => return Err(Error::TypeMismatch),
    })
}

/// concat uses type output functions. For example, boolout returns t/f,
/// whereas an explicit cast to text returns true/false.
pub(super) fn append_output(
    context: crate::EvalContext<'_>,
    result: &mut String,
    value: ScalarValueView<'_>,
    source: Oid,
) -> Result<(), Error> {
    match value {
        ScalarValueView::Null(_) => {}
        ScalarValueView::Signed { value, .. } if source == Oid::BOOL => {
            result.push(if value == 0 { 'f' } else { 't' });
        }
        ScalarValueView::Text { bytes, .. } => append_text(result, bytes, source)?,
        ScalarValueView::NamedEnum { .. } => result.push_str(value.named_enum_label()?),
        ScalarValueView::Float32 { value, .. } => {
            values::write_postgres_float(result, value).map_err(|_| Error::InvalidProgram)?;
        }
        ScalarValueView::Float64 { value, .. } => {
            values::write_postgres_float(result, value).map_err(|_| Error::InvalidProgram)?;
        }
        _ => result.push_str(&render(context, value, source)?),
    }
    Ok(())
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
    context: crate::EvalContext<'_>,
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
                ScalarValueView::Text { bytes, .. } if source == Oid::CHAR => {
                    let [byte] = bytes else { return Err(Error::TypeMismatch) };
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
        Oid::OID | Oid::REGPROC | Oid::REGTYPE => {
            if let ScalarValueView::Signed { value: n, .. } = view {
                if !(i64::from(i32::MIN)..=i64::from(u32::MAX)).contains(&n) {
                    return Err(Error::IntegerDomainOutOfRange);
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
                .map_err(|_| Error::InvalidText)?;
            if !(i64::from(i32::MIN)..=i64::from(u32::MAX)).contains(&n) {
                return Err(Error::IntegerDomainOutOfRange);
            }
            Ok(ScalarValue::bigint(i64::from(n as u32)))
        }
        Oid::CHAR => {
            let byte = match view {
                ScalarValueView::Signed { value, .. } => {
                    i8::try_from(value).map_err(|_| Error::IntegerDomainOutOfRange)? as u8
                }
                ScalarValueView::Text { bytes, .. } => values::parse_postgres_char(bytes),
                _ => return Err(Error::TypeMismatch),
            };
            Ok(ScalarValue::from_bytes(result, &[byte])?)
        }
        Oid::TEXT | Oid::INT4_ARRAY | Oid::NAME | Oid::VARCHAR | Oid::BPCHAR => {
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
            Ok(text(s))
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
                _ => Decimal::parse_literal(render(context, view, source)?.trim().as_bytes(), result),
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
            let s = render(context, view, source)?;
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
    context: crate::EvalContext<'_>,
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
        Implementation::Convert => convert(context, value, source_type, source, result),
        Implementation::Identity => Ok(value),
        Implementation::Negate => match view {
            ScalarValueView::Signed { value: n, .. } => convert(
                context,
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
        Implementation::SquareRoot => match view {
            ScalarValueView::Float64 { value, .. } if value < 0.0 => Err(Error::NegativeSquareRoot),
            ScalarValueView::Float64 { value, .. } => Ok(ScalarValue::double(value.sqrt())),
            ScalarValueView::Decimal { value, .. } => {
                // PostgreSQL estimates the root's digits before the decimal
                // point from the base-10000 weight, retaining the input scale.
                let (weight, _) = leading_group(value);
                let scale = numeric_scale(2 * weight + 1, value.scale());
                let target = decimal_type(MAX_PRECISION, scale)?;
                Ok(ScalarValue::decimal(value.square_root(&target).map_err(Error::Decimal)?)?)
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
            ScalarValueView::Signed { value, .. }
                if matches!(result.oid(), Oid::INT2 | Oid::INT4 | Oid::INT8) =>
            {
                let width = result.integer_width().ok_or(Error::TypeMismatch)?;
                super::exact_to_integer(width, i128::from(value).abs(), OverflowPolicy::Error)
                    .map_err(|_| Error::NumericFunctionOverflow)
            }
            _ => Err(Error::TypeMismatch),
        },
        Implementation::Length | Implementation::Octets => {
            let len = match view {
                ScalarValueView::Binary { bytes: b, .. } => b.len(),
                ScalarValueView::Text { bytes: b, .. } if function == Implementation::Octets => {
                    b.len()
                }
                ScalarValueView::Text { bytes: b, .. } => {
                    let s = std::str::from_utf8(b).map_err(|_| Error::InvalidText)?;
                    let mut rest = if source == Oid::BPCHAR { s.trim_end_matches(' ') } else { s };
                    let mut count = 0;
                    while !rest.is_empty() {
                        context.control.check().map_err(Error::Interrupted)?;
                        let (chunk, tail) = rest.split_at(rest.floor_char_boundary(4096));
                        count += chunk.chars().count();
                        rest = tail;
                    }
                    count
                }
                _ => return Err(Error::TypeMismatch),
            };
            Ok(ScalarValue::bigint(len as i64))
        }
        Implementation::Lower | Implementation::Upper => {
            let s = render(context, view, source)?;
            Ok(text(if function == Implementation::Lower {
                s.to_lowercase()
            } else {
                s.to_uppercase()
            }))
        }
        _ => Err(Error::InvalidProgram),
    }?;
    value.validate_type(result)?;
    Ok(value)
}

/// Weight and value of the first nonzero base-10000 digit.
fn leading_group(value: &Decimal) -> (i32, i32) {
    if value.is_zero() {
        return (0, 0);
    }
    let digits = value.coefficient().magnitude().to_str_radix(10);
    let power = digits.len() as i32 - i32::from(value.scale()) - 1;
    let width = power.rem_euclid(4) as usize + 1;
    let group = digits
        .bytes()
        .chain(std::iter::repeat(b'0'))
        .take(width)
        .fold(0, |group, digit| group * 10 + i32::from(digit - b'0'));
    (power.div_euclid(4), group)
}

fn numeric_scale(integer_digits: i32, input_scale: u8) -> u8 {
    // Aim for PostgreSQL's 16 significant digits within the local decimal limits.
    (16 - integer_digits).clamp(input_scale.into(), MAX_SCALE.into()) as u8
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
            let (lw, ld) = leading_group(l);
            let (rw, rd) = leading_group(r);
            let weight = lw - rw - i32::from(ld <= rd);
            decimal_type(MAX_PRECISION, numeric_scale(4 * weight, l.scale().max(r.scale())))?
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
