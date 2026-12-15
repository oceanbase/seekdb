// Copyright (c) 2025 OceanBase.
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
use std::error::Error;
use std::fmt::Write;

use bytes::{Buf, BufMut, BytesMut};
use pgwire::types::{format::FormatOptions, ToSqlText};
use postgres_types::{to_sql_checked, IsNull, ToSql, Type};

/// Retain the native binary codec while using PostgreSQL's thresholds
/// for scientific notation and omitting a redundant fractional zero.
#[derive(Debug)]
pub(super) struct Float<T>(pub T);

impl<T: ToSql> ToSql for Float<T> {
    fn to_sql(
        &self,
        ty: &Type,
        out: &mut BytesMut,
    ) -> Result<IsNull, Box<dyn Error + Sync + Send>> {
        self.0.to_sql(ty, out)
    }

    fn accepts(ty: &Type) -> bool {
        T::accepts(ty)
    }

    to_sql_checked!();
}

impl<T: ToSql + std::fmt::LowerExp + std::fmt::Display + Copy + Into<f64>> ToSqlText for Float<T> {
    fn to_sql_text(
        &self,
        _: &Type,
        out: &mut BytesMut,
        _: &FormatOptions,
    ) -> Result<IsNull, Box<dyn Error + Sync + Send>> {
        let value: f64 = self.0.into();
        let limit = if std::mem::size_of::<T>() == 4 {
            1e6
        } else {
            1e15
        };
        if value.is_infinite() {
            out.put_slice(if value.is_sign_negative() {
                b"-Infinity"
            } else {
                b"Infinity"
            });
        } else if value != 0.0 && !value.is_nan() && !(1e-4..limit).contains(&value.abs()) {
            let s = format!("{:e}", self.0);
            let (mantissa, exp) = s.split_once('e').ok_or("invalid float exponent")?;
            write!(out, "{mantissa}e{:+03}", exp.parse::<i32>()?)?;
        } else {
            write!(out, "{}", self.0)?;
        }
        Ok(IsNull::No)
    }
}

const POSITIVE: u16 = 0;
const NEGATIVE: u16 = 0x4000;
const GROUP_DIGITS: usize = 4;
const MAX_GROUPS: usize = 17;

#[derive(Debug)]
pub(super) struct Numeric(pub String);

impl Numeric {
    // PostgreSQL binary NUMERIC groups decimal digits in base 10,000.
    // The weight is the power of the first group and scale counts decimal digits.
    pub(super) fn decode(mut input: &[u8]) -> Option<String> {
        if input.len() < 8 {
            return None;
        }
        let count = usize::from(input.get_u16());
        let weight = i32::from(input.get_i16());
        let sign = input.get_u16();
        let scale = usize::from(input.get_u16());
        if count > MAX_GROUPS
            || input.len() != count * 2
            || !matches!(sign, POSITIVE | NEGATIVE)
            || weight.unsigned_abs() as usize > MAX_GROUPS
            || scale > MAX_GROUPS * GROUP_DIGITS
        {
            return None;
        }
        let groups = (0..count).map(|_| input.get_u16()).collect::<Vec<_>>();
        if groups.iter().any(|&group| group >= 10_000) {
            return None;
        }
        let group = |position: i32| {
            usize::try_from(weight - position)
                .ok()
                .and_then(|index| groups.get(index))
                .copied()
                .unwrap_or(0)
        };
        let mut text = String::new();
        if sign == NEGATIVE {
            text.push('-');
        }
        let first = weight.max(0);
        write!(&mut text, "{}", group(first)).unwrap();
        for position in (0..first).rev() {
            write!(&mut text, "{:04}", group(position)).unwrap();
        }
        if scale > 0 {
            text.push('.');
            let end = text.len() + scale;
            for index in 1..=scale.div_ceil(GROUP_DIGITS) {
                write!(&mut text, "{:04}", group(-(index as i32))).unwrap();
            }
            text.truncate(end);
        }
        Some(text)
    }
}

impl ToSql for Numeric {
    fn to_sql(
        &self,
        _: &Type,
        output: &mut BytesMut,
    ) -> Result<IsNull, Box<dyn Error + Sync + Send>> {
        let (sign, digits) = self
            .0
            .strip_prefix('-')
            .map_or((POSITIVE, self.0.as_str()), |digits| (NEGATIVE, digits));
        let (whole, fraction) = digits.split_once('.').unwrap_or((digits, ""));
        let whole_groups = whole.len().div_ceil(GROUP_DIGITS);
        let fraction_groups = fraction.len().div_ceil(GROUP_DIGITS);
        let whole_digits = format!("{whole:0>width$}", width = whole_groups * GROUP_DIGITS);
        let fraction_digits = format!(
            "{fraction:0<width$}",
            width = fraction_groups * GROUP_DIGITS
        );
        // numeric_send omits leading and trailing zero groups while keeping
        // the display scale, including inside binary record fields.
        let mut groups = Vec::with_capacity(whole_groups + fraction_groups);
        for digits in [&whole_digits, &fraction_digits] {
            for group in digits.as_bytes().as_chunks::<GROUP_DIGITS>().0 {
                groups.push(std::str::from_utf8(group)?.parse::<u16>()?);
            }
        }
        let first = groups.iter().position(|&n| n != 0).unwrap_or(groups.len());
        let end = groups.iter().rposition(|&n| n != 0).map_or(first, |i| i + 1);
        let weight = if first == end { 0 } else {
            i16::try_from(whole_groups)? - i16::try_from(first)? - 1
        };
        output.put_u16(u16::try_from(end - first)?);
        output.put_i16(weight);
        output.put_u16(if first == end { POSITIVE } else { sign });
        output.put_u16(u16::try_from(fraction.len())?);
        for &group in &groups[first..end] {
            output.put_u16(group);
        }
        Ok(IsNull::No)
    }

    fn accepts(pg_type: &Type) -> bool {
        *pg_type == Type::NUMERIC
    }

    to_sql_checked!();
}

impl ToSqlText for Numeric {
    fn to_sql_text(
        &self,
        _: &Type,
        output: &mut BytesMut,
        _: &FormatOptions,
    ) -> Result<IsNull, Box<dyn Error + Sync + Send>> {
        output.put_slice(self.0.as_bytes());
        Ok(IsNull::No)
    }
}

#[cfg(test)]
mod tests {
    use super::Numeric;

    #[test]
    fn decode_binary_numeric_with_fractional_weight_and_scale() {
        // One group at 10000^-2, with eight decimal places.
        let bytes = [0, 1, 255, 254, 64, 0, 0, 8, 0, 12];
        assert_eq!(Numeric::decode(&bytes).as_deref(), Some("-0.00000012"));
        assert!(Numeric::decode(&bytes[..9]).is_none());
    }
}
