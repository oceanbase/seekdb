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

use super::super::string;
use super::*;
use sql_types::postgres::{integer, parse_boolean};

fn overflow(_: values::DecimalError) -> Error {
    fail(
        SqlState::NUMERIC_VALUE_OUT_OF_RANGE,
        "value overflows numeric format",
    )
}

pub(super) fn calculate(op: &str, a: &Decimal, b: &Decimal) -> Result<Decimal> {
    let ty = Oid::NUMERIC.sql_type();
    match op {
        "+" => a.add(b, &ty),
        "-" => a.sub(b, &ty),
        "*" => a.mul(b, &ty),
        "/" | "%" if b.is_zero() => return Err(Error::DivisionByZero),
        "/" => a.numeric_divide(b),
        "%" => a.remainder(b),
        _ => return Err(Error::InvalidProgram),
    }
    .map_err(overflow)
}

fn numeric(name: &str, raw: &str, quoted: bool, args: &[&str]) -> Result<String> {
    let bad = |ty: &str| {
        fail(
            SqlState::NON_NUMERIC_SQL_JSON_ITEM,
            format!(
                r#"argument "{raw}" of jsonpath item method .{name}() is invalid for type {ty}"#
            ),
        )
    };
    let nonfinite = || {
        fail(
            SqlState::NON_NUMERIC_SQL_JSON_ITEM,
            format!("NaN or Infinity is not allowed for jsonpath item method .{name}()"),
        )
    };
    let text = raw.trim();
    match name {
        "integer" | "bigint" => {
            let value = if quoted {
                integer::signed(text).map_err(|_| bad(name))?
            } else {
                Decimal::postgres_input(text)
                    .map_err(overflow)?
                    .round_to_i128_saturating()
            };
            if i64::try_from(value).is_err() || (name == "integer" && i32::try_from(value).is_err())
            {
                return Err(bad(name));
            }
            Ok(value.to_string())
        }
        "boolean" => {
            let b = if quoted {
                parse_boolean(text)
            } else {
                text.parse::<i32>().ok().map(|n| n != 0)
            };
            Ok(b.ok_or_else(|| bad(name))?.to_string())
        }
        "double" => {
            let f = super::super::float::input(text, Oid::FLOAT8)
                .map_err(|_| bad("double precision"))?
                .as_float()?
                .ok_or(Error::InvalidProgram)?;
            if !f.is_finite() {
                return Err(nonfinite());
            }
            if !quoted {
                return Ok(raw.into());
            }
            Ok(Decimal::postgres_input(&format!("{f:.14e}"))
                .map_err(overflow)?
                .trimmed()
                .to_sql_text())
        }
        "decimal" | "number" => {
            let mut n = Decimal::postgres_input(text).map_err(|_| bad("numeric"))?;
            if !n.is_finite() {
                return Err(nonfinite());
            }
            if let Some(p) = args.first() {
                let range = |argument| {
                    fail(SqlState::NON_NUMERIC_SQL_JSON_ITEM,
                    format!("{argument} of jsonpath item method .decimal() is out of range for type integer"))
                };
                let precision = p.parse::<i32>().map_err(|_| range("precision"))?;
                let scale = args
                    .get(1)
                    .map_or(Ok(0), |s| s.parse::<i32>())
                    .map_err(|_| range("scale"))?;
                if !(1..=1000).contains(&precision) {
                    return Err(fail(
                        SqlState::INVALID_PARAMETER_VALUE,
                        format!("NUMERIC precision {precision} must be between 1 and 1000"),
                    ));
                }
                if !(-1000..=1000).contains(&scale) {
                    return Err(fail(
                        SqlState::INVALID_PARAMETER_VALUE,
                        format!("NUMERIC scale {scale} must be between -1000 and 1000"),
                    ));
                }
                let ty = sql_types::SqlType::numeric(precision as u16, scale as i16)
                    .ok_or_else(|| bad("numeric"))?;
                n = n.rescale(scale, true).map_err(|_| bad("numeric"))?;
                if scale < 0 {
                    if !n.is_zero()
                        && n.to_sql_text().trim_start_matches('-').len()
                            > (precision - scale) as usize
                    {
                        return Err(bad("numeric"));
                    }
                } else {
                    n = n.cast(&ty).map_err(|_| bad("numeric"))?;
                }
            }
            Ok(n.to_sql_text())
        }
        _ => Err(Error::InvalidProgram),
    }
}

impl<'d> Execution<'d> {
    pub(super) fn method(&self, v: Item<'d>, name: &str, args: &[&str]) -> Result<Item<'d>> {
        let wrong = |code, kind| {
            fail(
                code,
                format!("jsonpath item method .{name}() can only be applied to {kind}"),
            )
        };
        let kind = v.kind();
        let number = SqlState::NON_NUMERIC_SQL_JSON_ITEM;
        let invalid = SqlState::INVALID_PARAMETER_VALUE;
        let is_text = kind == "string" && v.date.is_none();
        let mut scratch =
            self.reserve(if is_text && !matches!(name, "type" | "string" | "size") {
                v.scalar()?.len()
            } else {
                0
            })?;
        let raw = match name {
            "type" => quote(v.date.map_or(kind, |d| d.name())),
            "size" if kind == "array" => self.child_count(&v)?.to_string(),
            "size" if self.lax => "1".into(),
            "size" => return Err(wrong(SqlState::SQL_JSON_ARRAY_NOT_FOUND, "an array")),
            "abs" | "floor" | "ceiling" => {
                let n = v.number().ok_or_else(|| wrong(number, "a numeric value"))?;
                if name == "abs" {
                    v.scalar()?.trim_start_matches('-').to_string()
                } else {
                    let i = n.rescale(0, false).map_err(overflow)?;
                    if n.compare(&i).is_ne() && n.is_negative() == (name == "floor") {
                        calculate(
                            if n.is_negative() { "-" } else { "+" },
                            &i,
                            &Decimal::from_integer(1),
                        )?
                        .to_sql_text()
                    } else {
                        i.to_sql_text()
                    }
                }
            }
            "string" if is_text || v.date.is_some() => return Ok(Item { date: None, ..v }),
            "string" if matches!(kind, "boolean" | "number") => quote(v.scalar()?),
            "string" => {
                return Err(wrong(
                    number,
                    "a boolean, string, numeric, or datetime value",
                ))
            }
            "boolean" if kind == "boolean" => return Ok(v),
            "boolean" | "integer" | "bigint" | "double" | "number" | "decimal" => {
                if !is_text && kind != "number" {
                    return Err(wrong(
                        number,
                        if name == "boolean" {
                            "a boolean, string, or numeric value"
                        } else {
                            "a string or numeric value"
                        },
                    ));
                }
                let decoded;
                let text = if is_text {
                    decoded = decode(v.scalar()?)?;
                    &decoded
                } else {
                    v.scalar()?
                };
                numeric(name, text, is_text, args)?
            }
            "date" | "time" | "time_tz" | "datetime" | "timestamp" | "timestamp_tz" => {
                if !is_text {
                    return Err(wrong(
                        SqlState::INVALID_ARGUMENT_FOR_SQL_JSON_DATETIME_FUNCTION,
                        "a string",
                    ));
                }
                let d = datetime::parse(&decode(v.scalar()?)?, name, args, self)?;
                return Ok(Item {
                    date: Some(d),
                    value: Content::Text(quote(&d.render()).into()),
                    id: 0,
                });
            }
            _ => {
                if !is_text {
                    return Err(wrong(invalid, "a string"));
                }
                let s = decode(v.scalar()?)?;
                let set = args.first().copied().unwrap_or(" ");
                match name {
                    "lower" => quote(&s.to_ascii_lowercase()),
                    "upper" => quote(&s.to_ascii_uppercase()),
                    "initcap" => quote(&string::initcap_c(&s)),
                    "ltrim" | "btrim" | "rtrim" => {
                        quote(string::trim(&s, set, name != "rtrim", name != "ltrim"))
                    }
                    "replace" => {
                        let to = args[1];
                        let mut len = s.len();
                        if !set.is_empty() {
                            for _ in s.matches(set) {
                                self.check()?;
                                len = (len - set.len()).saturating_add(to.len());
                            }
                        }
                        scratch.add(len)?;
                        quote(&string::replace_text(&s, set, to))
                    }
                    "split_part" => {
                        let field = args[1].parse::<i32>().map_err(|_| {
                            fail(invalid, "field position of jsonpath item method .split_part() is out of range for type integer")
                        })?;
                        if field == 0 {
                            return Err(fail(invalid,"field position of jsonpath item method .split_part() must not be zero"));
                        }
                        quote(string::split_field(&s, set, i64::from(field)))
                    }
                    _ => return Err(Error::InvalidProgram),
                }
            }
        };
        Ok(Item::new(raw))
    }
}
