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

//! PostgreSQL numeric to_char. First measure the whole template so a trailing
//! sign or fill modifier can affect earlier digits, then emit in template order.
//! The two passes borrow the format string and never expand it into a node list.

use crate::{FunctionCall, FunctionError};
use sql_error::{Diagnostic, SqlState};
use sql_types::{Oid, SqlType};
use values::{Decimal, ScalarValue, ScalarValueView};

#[derive(Clone, Copy)]
enum Part {
    Digit,
    Zero,
    Decimal,
    Group,
    Currency,
    Sign,
    Minus,
    Plus,
    Both,
    Brackets,
    Fill,
    Scale,
    Blank,
    Ordinal(bool),
    Roman(bool),
    Scientific,
    Spell,
    Literal(char),
}

fn parts(pattern: &str) -> impl Iterator<Item = Part> + '_ {
    use Part::*;
    let mut chars = pattern.chars();
    let mut quoted = false;
    std::iter::from_fn(move || {
        loop {
            let c = chars.next()?;
            if c == '"' {
                quoted = !quoted;
                continue;
            }
            if c == '\\' && (quoted || chars.as_str().starts_with('"')) {
                return chars.next().map(Literal);
            }
            if quoted {
                return Some(Literal(c));
            }
            // Keywords have uppercase and lowercase spellings. Unrecognized
            // characters (including multibyte literals) pass through unchanged.
            let token = match c {
                '9' => Digit,
                '0' => Zero,
                '.' | 'D' | 'd' => Decimal,
                ',' | 'G' | 'g' => Group,
                'L' | 'l' => Currency,
                'B' | 'b' => Blank,
                'V' | 'v' => Scale,
                'E' | 'e'
                    if chars
                        .as_str()
                        .starts_with(if c == 'E' { "EEE" } else { "eee" }) =>
                {
                    chars.nth(2);
                    Scientific
                }
                _ => {
                    let mut rest = chars.clone();
                    let pair = match (c, rest.next()) {
                        ('F', Some('M')) | ('f', Some('m')) => Fill,
                        ('M', Some('I')) | ('m', Some('i')) => Minus,
                        ('P', Some('L')) | ('p', Some('l')) => Plus,
                        ('P', Some('R')) | ('p', Some('r')) => Brackets,
                        ('S', Some('G')) | ('s', Some('g')) => Both,
                        ('S', Some('P')) | ('s', Some('p')) => Spell,
                        ('T', Some('H')) | ('t', Some('h')) => Ordinal(c == 'T'),
                        ('R', Some('N')) | ('r', Some('n')) => Roman(c == 'R'),
                        ('S' | 's', _) => return Some(Sign),
                        _ => return Some(Literal(c)),
                    };
                    chars = rest;
                    pair
                }
            };
            return Some(token);
        }
    })
}

#[derive(Default)]
struct Format {
    before: usize,
    after: usize,
    decimal: bool,
    scale: Option<usize>,
    first_zero: Option<usize>,
    keep_fraction: usize,
    sign_at: Option<usize>,
    minus: bool,
    plus: bool,
    brackets: bool,
    fill: bool,
    blank: bool,
    roman: bool,
    scientific: bool,
}

fn syntax(message: &str) -> FunctionError {
    FunctionError::Function(Box::new(Diagnostic::error(SqlState::SYNTAX_ERROR, message)))
}

fn incompatible(name: &str, allowed: &str) -> FunctionError {
    let mut report = Diagnostic::error(
        SqlState::SYNTAX_ERROR,
        format!(r#""{name}" is incompatible with other formats"#),
    );
    report.detail = Some(format!(
        r#""{name}" may only be used together with {allowed}."#
    ));
    FunctionError::Function(Box::new(report))
}

impl Format {
    fn parse(pattern: &str) -> Result<Self, FunctionError> {
        use Part::*;
        let mut f = Self::default();
        for part in parts(pattern) {
            if matches!(part, Literal(_)) {
                continue;
            }
            if f.scientific && !matches!(part, Scientific) {
                return Err(syntax(r#""EEEE" must be the last pattern used"#));
            }
            match part {
                Digit | Zero if f.brackets => {
                    return Err(syntax(if matches!(part, Zero) {
                        r#""0" must be ahead of "PR""#
                    } else {
                        r#""9" must be ahead of "PR""#
                    }));
                }
                Digit | Zero if f.decimal => {
                    f.after += 1;
                    if matches!(part, Zero) {
                        f.keep_fraction = f.after;
                    }
                }
                Digit => match &mut f.scale {
                    Some(power) => *power += 1,
                    None => f.before += 1,
                },
                Zero => {
                    f.first_zero.get_or_insert(f.before);
                    f.before += 1;
                }
                Decimal if f.decimal => return Err(syntax("multiple decimal points")),
                Decimal if f.scale.is_some() => {
                    return Err(syntax(r#"cannot use "V" and decimal point together"#));
                }
                Scale if f.decimal => {
                    return Err(syntax(r#"cannot use "V" and decimal point together"#));
                }
                Decimal => f.decimal = true,
                Scale => {
                    f.scale.get_or_insert(0);
                }
                Blank if f.before == 0 && f.after == 0 => f.blank = true,
                Fill => f.fill = true,
                Sign if f.sign_at.is_some() => return Err(syntax(r#"cannot use "S" twice"#)),
                Sign if f.plus || f.minus || f.brackets => {
                    return Err(syntax(r#"cannot use "S" and "PL"/"MI"/"SG"/"PR" together"#));
                }
                Sign => f.sign_at = Some(f.before),
                Minus | Plus | Both if f.sign_at.is_some() => {
                    let code = match part {
                        Minus => "MI",
                        Plus => "PL",
                        _ => "SG",
                    };
                    return Err(syntax(&format!(r#"cannot use "S" and "{code}" together"#)));
                }
                Minus => f.minus = true,
                Plus => f.plus = true,
                Both => {
                    f.plus = true;
                    f.minus = true;
                }
                Brackets if f.sign_at.is_some() || f.plus || f.minus => {
                    return Err(syntax(r#"cannot use "PR" and "S"/"PL"/"MI"/"SG" together"#));
                }
                Brackets => f.brackets = true,
                Roman(_) if f.roman => return Err(syntax(r#"cannot use "RN" twice"#)),
                Roman(_) => f.roman = true,
                Scientific if f.scientific => return Err(syntax(r#"cannot use "EEEE" twice"#)),
                Scientific => f.scientific = true,
                _ => (),
            }
            let modified = f.blank
                || f.sign_at.is_some()
                || f.brackets
                || f.plus
                || f.minus
                || f.scale.is_some();
            if f.scientific && (modified || f.fill || f.roman) {
                return Err(incompatible("EEEE", "digit and decimal point patterns"));
            }
            if f.roman && (modified || f.decimal || f.first_zero.is_some()) {
                return Err(incompatible("RN", r#""FM""#));
            }
        }
        f.before += f.scale.unwrap_or(0);
        Ok(f)
    }

    fn render(&self, pattern: &str, value: i64, ty: Oid) -> Result<String, FunctionError> {
        if self.scientific {
            return Ok(scientific(value, self.after, ty));
        }
        if self.roman {
            return Ok(roman(pattern, value, self.fill));
        }
        let value = if let Some(scale) = self.scale {
            // PG checks both the power of ten and the product in the input
            // type. Even zero cannot be scaled by an unrepresentable factor.
            let overflow = || super::cast::range_error(ty.display_name());
            let scale = u32::try_from(scale).map_err(|_| overflow())?;
            let factor = 10_i64.checked_pow(scale).ok_or_else(overflow)?;
            let scaled = value.checked_mul(factor).ok_or_else(overflow)?;
            if ty == Oid::INT4 && (i32::try_from(factor).is_err() || i32::try_from(scaled).is_err())
            {
                return Err(overflow());
            }
            scaled
        } else {
            value
        };
        Ok(self.fixed(pattern, &value.to_string()))
    }

    fn signs(&self, negative: bool) -> (Option<char>, Option<char>) {
        let sign = if negative { '-' } else { '+' };
        if let Some(pos) = self.sign_at {
            return if pos == self.before {
                (None, Some(sign))
            } else {
                (Some(sign), None)
            };
        }
        if self.brackets && !self.minus && !self.plus {
            return if negative {
                (Some('<'), Some('>'))
            } else if self.fill {
                (None, None)
            } else {
                (Some(' '), Some(' '))
            };
        }
        let prefix = if self.minus {
            None
        } else if negative {
            Some('-')
        } else {
            (!self.fill).then_some(' ')
        };
        (prefix, None)
    }

    fn fixed(&self, pattern: &str, value: &str) -> String {
        use Part::*;
        let negative = value.starts_with('-');
        let unsigned = value.trim_start_matches('-');
        let (digits, fraction) = unsigned.split_once('.').unwrap_or((unsigned, ""));
        let special = matches!(digits, "NaN" | "Infinity");
        let overflow = digits.len() > self.before;
        let pad = self.before.saturating_sub(digits.len());
        let places = if special && !overflow {
            0
        } else if self.fill && !overflow {
            self.keep_fraction.max(fraction.trim_end_matches('0').len())
        } else {
            self.after
        };
        let hide_zero = digits == "0" && self.first_zero.is_none() && places > 0;
        let first = pad.min(self.first_zero.unwrap_or(pad));
        let (mut prefix, suffix) = self.signs(negative);
        let mut output = String::with_capacity(pattern.len() + 2);
        let mut position = 0;
        let mut started = false;
        for part in parts(pattern) {
            match part {
                Digit | Zero | Decimal => {
                    let i = position;
                    position += 1;
                    if i < first || (hide_zero && i < self.before) {
                        if !self.fill {
                            output.push(' ');
                        }
                        continue;
                    }
                    if let Some(c) = prefix.take() {
                        output.push(c);
                    }
                    if i < self.before {
                        output.push(if overflow {
                            '#'
                        } else if i < pad {
                            '0'
                        } else {
                            digits.as_bytes()[i - pad] as char
                        });
                        started = true;
                    } else if i == self.before {
                        if (self.after > 0 && !special) || overflow {
                            output.push('.');
                        }
                    } else if i <= self.before + places {
                        let digit = fraction
                            .as_bytes()
                            .get(i - self.before - 1)
                            .copied()
                            .unwrap_or(b'0');
                        output.push(if overflow { '#' } else { digit as char });
                        started = true;
                    }
                    if i + 1 == self.before + usize::from(self.decimal) + places {
                        if let Some(c) = suffix {
                            output.push(c);
                        }
                    }
                }
                Group if started => output.push(','),
                Group if !self.fill => output.push(' '),
                // LC_MONETARY=C supplies a single blank currency marker.
                Currency => output.push(' '),
                Both => output.push(if negative { '-' } else { '+' }),
                Plus if !negative => output.push('+'),
                Minus if negative => output.push('-'),
                Plus | Minus if !self.fill => output.push(' '),
                Ordinal(upper) if !self.decimal && !overflow && !negative => {
                    let last = digits
                        .get(digits.len().saturating_sub(2)..)
                        .and_then(|s| s.parse::<u8>().ok())
                        .unwrap_or(0);
                    let suffix = match (last, last % 10) {
                        (11..=13, _) => "TH",
                        (_, 1) => "ST",
                        (_, 2) => "ND",
                        (_, 3) => "RD",
                        _ => "TH",
                    };
                    if upper {
                        output.push_str(suffix);
                    } else {
                        output.push_str(&suffix.to_ascii_lowercase());
                    }
                }
                Literal(c) => output.push(c),
                _ => (),
            }
        }
        output
    }
}

fn roman(pattern: &str, mut value: i64, fill: bool) -> String {
    let mut digits = String::new();
    if !(1..=3999).contains(&value) {
        digits.push_str("###############");
    } else {
        for (unit, symbol) in [
            (1000, "M"),
            (900, "CM"),
            (500, "D"),
            (400, "CD"),
            (100, "C"),
            (90, "XC"),
            (50, "L"),
            (40, "XL"),
            (10, "X"),
            (9, "IX"),
            (5, "V"),
            (4, "IV"),
            (1, "I"),
        ] {
            while value >= unit {
                digits.push_str(symbol);
                value -= unit;
            }
        }
    }
    let mut result = String::new();
    for part in parts(pattern) {
        match part {
            Part::Literal(c) => result.push(c),
            Part::Roman(upper) => {
                if !upper {
                    digits.make_ascii_lowercase();
                }
                if !fill {
                    result.extend(std::iter::repeat_n(' ', 15 - digits.len()));
                }
                result.push_str(&digits);
            }
            _ => (),
        }
    }
    result
}

fn scientific(value: i64, places: usize, ty: Oid) -> String {
    // int4 uses nearest-even printf rounding; int8 rounds an exact decimal
    // coefficient with ties away from zero. Keep all 19 significant digits.
    let magnitude = value.unsigned_abs();
    let mut exponent = magnitude.checked_ilog10().unwrap_or(0) as usize;
    let mut digits = if places < exponent {
        let factor = 10_u64.pow((exponent - places) as u32);
        let mut coefficient = magnitude / factor;
        let remainder = magnitude % factor;
        if remainder > factor / 2
            || (remainder == factor / 2 && (ty == Oid::INT8 || coefficient % 2 != 0))
        {
            coefficient += 1;
        }
        if coefficient == 10_u64.pow((places + 1) as u32) {
            coefficient /= 10;
            exponent += 1;
        }
        coefficient.to_string()
    } else {
        magnitude.to_string()
    };
    digits.extend(std::iter::repeat_n('0', places + 1 - digits.len()));
    if places > 0 {
        digits.insert(1, '.');
    }
    let sign = if value < 0 { '-' } else { ' ' };
    format!("{sign}{digits}e+{exponent:02}")
}

pub(crate) fn format_integer(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    let value = call
        .value(0)?
        .as_i64()?
        .ok_or(FunctionError::TypeMismatch)?;
    let pattern = call.text(1)?;
    let rendered =
        Format::parse(&pattern)?.render(&pattern, value, call.argument_type(0)?.oid())?;
    Ok(super::cast::text(rendered))
}

fn scientific_decimal(value: &Decimal, places: usize) -> String {
    let mut digits = value.coefficient().magnitude().to_str_radix(10);
    let mut exponent = if value.is_zero() {
        0
    } else {
        digits.len() as i32 - i32::from(value.scale()) - 1
    };
    let width = places + 1;
    if digits.len() > width {
        let round = digits.as_bytes()[width] >= b'5';
        digits.truncate(width);
        if round {
            let mut bytes = digits.into_bytes();
            let carry = bytes.iter_mut().rev().all(|d| {
                if *d == b'9' {
                    *d = b'0';
                    true
                } else {
                    *d += 1;
                    false
                }
            });
            if carry {
                exponent += 1;
                bytes[0] = b'1';
            }
            digits = String::from_utf8(bytes).expect("decimal digits");
        }
    }
    digits.extend(std::iter::repeat_n('0', width - digits.len()));
    if places > 0 {
        digits.insert(1, '.');
    }
    let sign = if value.is_negative() { '-' } else { ' ' };
    format!("{sign}{digits}e{exponent:+03}")
}

impl Format {
    fn nonfinite_scientific(&self) -> String {
        format!(
            " {}.{}",
            "#".repeat(self.before),
            "#".repeat(self.after + 4)
        )
    }

    fn render_decimal(&self, pattern: &str, value: &Decimal) -> Result<String, FunctionError> {
        if self.scientific {
            return Ok(if value.is_finite() {
                scientific_decimal(value, self.after)
            } else {
                self.nonfinite_scientific()
            });
        }
        if self.roman {
            let n = if value.is_finite() {
                i64::try_from(value.round_to_i128_saturating()).unwrap_or(0)
            } else {
                0
            };
            return Ok(roman(pattern, n, self.fill));
        }
        let scaled;
        let value = if let Some(scale) = self.scale {
            let multiplier =
                Decimal::postgres_input(&format!("1e{scale}")).map_err(FunctionError::Decimal)?;
            scaled = value
                .mul(&multiplier, &Oid::NUMERIC.sql_type())
                .map_err(FunctionError::Decimal)?;
            &scaled
        } else {
            value
        };
        let rounded = value
            .rescale(self.after as i32, true)
            .map_err(FunctionError::Decimal)?;
        Ok(self.fixed(pattern, &rounded.to_sql_text()))
    }

    fn render_float(&mut self, pattern: &str, mut value: f64, single: bool) -> String {
        if self.scientific {
            if !value.is_finite() {
                return self.nonfinite_scientific();
            }
            let sign = if value.is_sign_negative() { '-' } else { ' ' };
            let raw = format!("{:.*e}", self.after, value.abs());
            let (coefficient, exponent) = raw.split_once('e').expect("exponential format");
            let exponent: i32 = exponent.parse().expect("floating-point exponent");
            return format!("{sign}{coefficient}e{exponent:+03}");
        }
        if self.roman {
            return roman(pattern, value.round_ties_even() as i64, self.fill);
        }
        if let Some(scale) = self.scale {
            let multiple = 10f64.powi(scale as i32);
            value = if single {
                f64::from(value as f32 * multiple as f32)
            } else {
                value * multiple
            };
        }
        let raw = if value.is_infinite() {
            if value < 0.0 {
                "-Infinity".to_owned()
            } else {
                "Infinity".to_owned()
            }
        } else {
            value.to_string()
        };
        let pre = if value.is_finite() {
            format!("{:.0}", value.abs()).len()
        } else {
            raw.trim_start_matches('-').len()
        };
        let precision: usize = if single { 6 } else { 15 };
        self.after = self.after.min(precision.saturating_sub(pre));
        self.keep_fraction = self.keep_fraction.min(self.after);
        if value.is_finite() {
            self.fixed(pattern, &format!("{:.*}", self.after, value))
        } else {
            self.fixed(pattern, &raw)
        }
    }
}

pub(crate) fn format_number(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    let pattern = call.text(1)?;
    if pattern.is_empty() {
        return Ok(ScalarValue::NULL);
    }
    let mut format = Format::parse(&pattern)?;
    let rendered = match call.view(0)? {
        ScalarValueView::Decimal { value, .. } => format.render_decimal(&pattern, value)?,
        ScalarValueView::Float32 { value, .. } => {
            format.render_float(&pattern, f64::from(value), true)
        }
        ScalarValueView::Float64 { value, .. } => format.render_float(&pattern, value, false),
        _ => return Err(FunctionError::TypeMismatch),
    };
    Ok(super::cast::text(rendered))
}

fn invalid_number(message: &str) -> FunctionError {
    FunctionError::Function(Box::new(Diagnostic::error(
        SqlState::INVALID_TEXT_REPRESENTATION,
        message,
    )))
}

fn read_roman(input: &str) -> Result<Decimal, FunctionError> {
    let input = input.trim_start();
    let mut last = 0;
    let mut total = 0;
    let mut length = 0;
    for ch in input.bytes() {
        let digit = match ch.to_ascii_uppercase() {
            b'I' => 1,
            b'V' => 5,
            b'X' => 10,
            b'L' => 50,
            b'C' => 100,
            b'D' => 500,
            b'M' => 1000,
            _ => break,
        };
        length += 1;
        if length > 15 {
            return Err(invalid_number("invalid Roman numeral"));
        }
        total += if digit > last {
            digit - 2 * last
        } else {
            digit
        };
        last = digit;
    }
    // Only canonical subtractive forms are legal.
    if !(1..=3999).contains(&total)
        || !input[..length].eq_ignore_ascii_case(&roman("RN", total, true))
    {
        return Err(invalid_number("invalid Roman numeral"));
    }
    Ok(Decimal::from_integer(total.into()))
}

impl Format {
    fn read(&self, input: &str, pattern: &str) -> Result<Decimal, FunctionError> {
        let empty = || invalid_number(r#"invalid input syntax for type numeric: " ""#);
        if input.is_empty() {
            return Err(empty());
        }
        if self.roman {
            return read_roman(input);
        }
        if self.scientific {
            return Err(FunctionError::Function(Box::new(Diagnostic::error(
                SqlState::FEATURE_NOT_SUPPORTED,
                r#""EEEE" not supported for input"#,
            ))));
        }
        let mut chars = input.chars().peekable();
        let mut result = String::new();
        let mut sign = None;
        let mut digits = 0;
        let mut decimal = false;
        let mut scale = 0;
        for part in parts(pattern) {
            if chars.peek().is_none() {
                break;
            }
            match part {
                Part::Zero | Part::Digit | Part::Decimal => {
                    chars.next_if_eq(&' ');
                    if sign.is_none() && digits == 0 && !matches!(part, Part::Decimal) {
                        sign = chars
                            .next_if(|&ch| matches!(ch, '-' | '+') || (ch == '<' && self.brackets));
                    }
                    match chars.next() {
                        Some(ch) if ch.is_ascii_digit() => {
                            if decimal {
                                if scale == self.after {
                                    break;
                                }
                                scale += 1;
                            }
                            digits += 1;
                            result.push(ch);
                        }
                        Some('.') if self.decimal && !decimal => {
                            decimal = true;
                            result.push('.');
                        }
                        Some(ch @ ('-' | '+'))
                            if self.sign_at.is_some() || self.minus || self.plus =>
                        {
                            sign.get_or_insert(ch);
                        }
                        _ => {}
                    }
                    if sign.is_none() && self.sign_at.is_some() {
                        sign = chars.next_if(|ch| matches!(ch, '-' | '+'));
                    }
                }
                Part::Group => {
                    chars.next_if_eq(&',');
                }
                Part::Currency | Part::Ordinal(_) => {
                    let count = if matches!(part, Part::Currency) { 1 } else { 2 };
                    for _ in 0..count {
                        chars.next_if(|ch| !ch.is_ascii_digit() && !matches!(ch, '-' | '+' | '.'));
                    }
                }
                Part::Literal(_) => {
                    chars.next();
                }
                Part::Minus | Part::Plus | Part::Both => {
                    if let Some(ch) = chars.next_if(|ch| matches!(ch, '-' | '+')) {
                        sign.get_or_insert(ch);
                    }
                }
                _ => {}
            }
        }
        if digits == 0 {
            return Err(empty());
        }
        if matches!(sign, Some('-' | '<')) {
            result.insert(0, '-');
        }
        let value = Decimal::postgres_input(&result).map_err(FunctionError::Decimal)?;
        if digits - scale > self.before {
            let ty = SqlType::numeric((self.before + scale) as u16, scale as i16)
                .ok_or(FunctionError::TypeMismatch)?;
            value
                .cast(&ty)
                .map_err(|_| super::cast::numeric_overflow(&ty))?;
        }
        if let Some(power) = self.scale {
            let factor = Decimal::from_integer(10)
                .raised_to(&Decimal::from_integer(-(power as i128)))
                .map_err(FunctionError::Decimal)?;
            return value
                .mul(&factor, &Oid::NUMERIC.sql_type())
                .map_err(FunctionError::Decimal);
        }
        Ok(value)
    }
}

pub(crate) fn parse_number(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    let pattern = call.text(1)?;
    if pattern.is_empty() {
        return Ok(ScalarValue::NULL);
    }
    let result = Format::parse(&pattern)?.read(&call.text(0)?, &pattern)?;
    Ok(ScalarValue::decimal(result)?)
}
