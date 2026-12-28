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

//! PG item methods and exact decimal arithmetic. Delegate only one scalar at a time.
use super::*;
use scalar::method_error;

fn range_error(_: values::DecimalError) -> Error {
    report(
        SqlState::NUMERIC_VALUE_OUT_OF_RANGE,
        "value overflows numeric format",
    )
}
pub(super) fn arithmetic(op: &str, a: &Decimal, b: &Decimal) -> Result<String> {
    let ty = Oid::NUMERIC.sql_type();
    if matches!(op, "/" | "%") && b.is_zero() {
        return Err(Error::DivisionByZero);
    }
    let n = match op {
        "+" => a.add(b, &ty),
        "-" => a.sub(b, &ty),
        "*" => a.mul(b, &ty),
        "/" => a.numeric_divide(b),
        "%" => a.remainder(b),
        _ => return Err(Error::InvalidProgram),
    };
    Ok(n.map_err(range_error)?.to_sql_text())
}

fn literal(expr: &Expr) -> Option<&str> {
    match expr {
        Expr::String(v) | Expr::Number(v) => Some(v),
        _ => None,
    }
}

fn argument(name: &str, ty: &str, value: &str) -> Error {
    method_error(
        name,
        format!(r#"argument "{value}" of jsonpath item method .{name}() is invalid for type {ty}"#),
    )
}

// PG19 jpiDouble checks the float8 range of both input kinds. Only strings
// go through float8_numeric, which prints DBL_DIG significant digits.
fn double(raw: &str) -> Result<String> {
    let decoded = raw.starts_with('"').then(|| unquote(raw)).transpose()?;
    let text = decoded.as_deref().unwrap_or(raw);
    let number = super::super::float::input(text, Oid::FLOAT8)
        .map_err(|_| argument("double", "double precision", text))?
        .as_float().ok().flatten().ok_or(Error::InvalidProgram)?;
    if !number.is_finite() {
        return Err(method_error("double", "NaN or Infinity is not allowed for jsonpath item method .double()"));
    }
    if decoded.is_none() {
        return Ok(raw.to_owned());
    }
    let decimals = f64::DIGITS as usize - 1;
    let rounded = Decimal::postgres_input(&format!("{number:.decimals$e}")).map_err(range_error)?;
    Ok(rounded.trimmed().to_sql_text())
}

fn decimal(name: &str, raw: &str, args: &[Expr]) -> Result<String> {
    let value = if raw.starts_with('"') {
        unquote(raw)?
    } else {
        raw.to_owned()
    };
    let text = value.trim();
    let bad = || argument(name, "numeric", &value);
    let mut n = Decimal::postgres_input(text).map_err(|_| bad())?;
    if !n.is_finite() {
        return Err(method_error(
            name,
            format!("NaN or Infinity is not allowed for jsonpath item method .{name}()"),
        ));
    }
    if !args.is_empty() {
        let int = |i: usize, field: &str| -> Result<i32> {
            args.get(i).and_then(literal).unwrap_or("0").parse().map_err(|_| {
                method_error(
                    name,
                    format!("{field} of jsonpath item method .decimal() is out of range for type integer"),
                )
            })
        };
        let (precision, scale) = (int(0, "precision")?, int(1, "scale")?);
        if !(1..=1000).contains(&precision) {
            return Err(report(
                SqlState::INVALID_PARAMETER_VALUE,
                format!("NUMERIC precision {precision} must be between 1 and 1000"),
            ));
        }
        if !(-1000..=1000).contains(&scale) {
            return Err(report(
                SqlState::INVALID_PARAMETER_VALUE,
                format!("NUMERIC scale {scale} must be between -1000 and 1000"),
            ));
        }
        let ty = sql_types::SqlType::numeric(precision as u16, scale as i16).ok_or_else(bad)?;
        n = n.rescale(scale, true).map_err(|_| bad())?;
        if scale < 0 {
            if !n.is_zero() && n.to_sql_text().trim_start_matches('-').len() > (precision - scale) as usize {
                return Err(bad());
            }
        } else {
            n = n.cast(&ty).map_err(|_| bad())?;
        }
    }
    Ok(n.to_sql_text())
}

impl<'d> Context<'d> {
    pub(super) fn method(&self, value: &Item<'d>, step: &Step, dest: &mut Items<'d>) -> Result<()> {
        let Step::Method(name, args) = step else {
            return Err(Error::InvalidProgram);
        };
        let name = name.as_str();
        let invalid = |what: &str| {
            method_error(
                name,
                format!("jsonpath item method .{name}() can only be applied to {what}"),
            )
        };
        let ty = kind(value);
        let v = match name {
            "type" => quote(value.datetime.map_or(ty, |dt| dt.name())),
            "size" if ty == "array" => self.array_len(value)?
                .to_string(),
            "size" if self.lax => "1".into(),
            "size" => return Err(invalid("an array")),
            "abs" | "floor" | "ceiling" => {
                let n = numeric(value).ok_or_else(|| {
                    report(
                        SqlState::NON_NUMERIC_SQL_JSON_ITEM,
                        format!("jsonpath item method .{name}() can only be applied to a numeric value"),
                    )
                })?;
                if name == "abs" {
                    value.trim_start_matches('-').to_owned()
                } else {
                    let whole = n.rescale(0, false).map_err(range_error)?;
                    if n.compare(&whole).is_ne() && n.is_negative() == (name == "floor") {
                        arithmetic(
                            if n.is_negative() { "-" } else { "+" },
                            &whole,
                            &Decimal::from_integer(1),
                        )?
                    } else {
                        whole.to_sql_text()
                    }
                }
            }
            "keyvalue" => {
                if ty != "object" {
                    return Err(invalid("an object"));
                }
                let mut cursor = pg::container::ContainerCursor::default();
                while !self.complete(dest) {
                    let Some(entry) = self.read(&mut cursor, value)? else { break };
                    let key = quote(&entry.key.ok_or(Error::InvalidText)?);
                    let v = &value[entry.value];
                    let mut prefix = format!(r#"{{"id": {}, "key": {key}, "value": "#, value.id);
                    self.check_budget(self.retained.get().saturating_add(prefix.len()+v.len()+1))?;
                    prefix.reserve_exact(v.len()+1);
                    prefix.push_str(v);
                    prefix.push('}');
                    self.push(dest,prefix)?;
                }
                return Ok(());
            }
            "string" if matches!(ty, "string" | "boolean" | "number") => self.scalar(value, step)?,
            "string" => return Err(invalid("a boolean, string, numeric, or datetime value")),
            "integer" | "bigint" if ty == "string" => {
                let s = unquote(value)?;
                sql_types::postgres::integer::signed(&s)
                    .ok()
                    .and_then(|n| i64::try_from(n).ok())
                    .filter(|&n| name == "bigint" || i32::try_from(n).is_ok())
                    .ok_or_else(|| argument(name, name, &s))?
                    .to_string()
            }
            // PG accepts unique boolean prefixes but rejects scaled numerics like 1.00.
            "boolean" => {
                let truth = match ty {
                    "string" => {
                        let s = unquote(value)?;
                        sql_types::postgres::parse_boolean(s.trim())
                            .ok_or_else(|| argument(name, name, &s))?
                    }
                    "number" => value.parse::<i32>().map_err(|_| argument(name, name, value))? != 0,
                    "boolean" => return self.push(dest, value.clone()),
                    _ => return Err(invalid("a boolean, string, or numeric value")),
                };
                truth.to_string()
            }
            "integer" | "bigint" | "number" | "decimal" | "double" if !matches!(ty, "number" | "string") => {
                return Err(invalid("a string or numeric value"))
            }
            "integer" | "bigint" => self.scalar(value, step)?,
            "double" => double(value)?,
            "number" | "decimal" => decimal(name, value, args)?,
            _ if ty != "string" => return Err(invalid("a string")),
            "date" | "datetime" | "time" | "time_tz" | "timestamp" | "timestamp_tz" => {
                let text = if matches!(args.first(), Some(Expr::String(_))) {
                    unquote(&self.scalar(value, step)?)?
                } else {
                    unquote(value)?
                };
                let dt = datetime::parse(&text, name, args, self)?;
                return self.push(
                    dest,
                    Item {
                        raw: quote(&dt.text()).into(),
                        datetime: Some(dt),
                        id: 0,
                    },
                );
            }
            "lower" => quote(&unquote(value)?.to_ascii_lowercase()),
            "upper" => quote(&unquote(value)?.to_ascii_uppercase()),
            "initcap" => quote(&super::super::string::initcap_c(&unquote(value)?)),
            "replace" | "split_part" | "btrim" | "ltrim" | "rtrim" => self.scalar(value, step)?,
            _ => return Err(Error::InvalidProgram),
        };
        self.push(dest, v)
    }
}
