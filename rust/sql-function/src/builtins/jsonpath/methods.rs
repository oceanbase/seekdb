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

//! SQL/JSON item conversions use exact PostgreSQL numeric operations.
use super::*;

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
    report(
        SqlState::SQL_JSON_ITEM_CANNOT_BE_CAST_TO_TARGET_TYPE,
        format!(r#"argument "{value}" of jsonpath item method .{name}() is invalid for type {ty}"#),
    )
}

fn string_method(s: &str, name: &str, args: &[Expr]) -> Result<String> {
    let first = args.first().and_then(literal).unwrap_or(" ");
    let second = args.get(1).and_then(literal).unwrap_or("");
    let trim = |c: char| first.contains(c);
    Ok(match name {
        "lower" => s.to_ascii_lowercase(),
        "upper" => s.to_ascii_uppercase(),
        "initcap" => {
            let mut beginning = true;
            s.chars()
                .map(|c| {
                    let out = if beginning {
                        c.to_ascii_uppercase()
                    } else {
                        c.to_ascii_lowercase()
                    };
                    beginning = !c.is_ascii_alphanumeric();
                    out
                })
                .collect()
        }
        "ltrim" => s.trim_start_matches(trim).into(),
        "rtrim" => s.trim_end_matches(trim).into(),
        "btrim" => s.trim_matches(trim).into(),
        "replace" if first.is_empty() => s.into(),
        "replace" => s.replace(first, second),
        "split_part" => {
            let n=second.parse::<i32>().map_err(|_|report(SqlState::NUMERIC_VALUE_OUT_OF_RANGE,"field position of jsonpath item method .split_part() is out of range for type integer"))?;
            if n == 0 {
                return Err(report(
                    SqlState::INVALID_PARAMETER_VALUE,
                    "field position of jsonpath item method .split_part() must not be zero",
                ));
            }
            if first.is_empty() {
                if n.unsigned_abs() == 1 {
                    s.into()
                } else {
                    String::new()
                }
            } else {
                let index = n.unsigned_abs() as usize - 1;
                if n < 0 {
                    s.rsplit(first).nth(index)
                } else {
                    s.split(first).nth(index)
                }
                .unwrap_or_default()
                .into()
            }
        }
        _ => return Err(Error::InvalidProgram),
    })
}

fn convert(name: &str, raw: &str, args: &[Expr]) -> Result<String> {
    let quoted = raw.starts_with('"');
    let value = if quoted {
        unquote(raw)?
    } else {
        raw.to_owned()
    };
    let text = value.trim();
    let bad = |ty| argument(name, ty, &value);
    if name == "boolean" {
        if quoted {
            let truth = match text.to_ascii_lowercase().as_str() {
                "1" | "t" | "tr" | "tru" | "true" | "y" | "ye" | "yes" | "on" => true,
                "0" | "f" | "fa" | "fal" | "fals" | "false" | "n" | "no" | "of" | "off" => false,
                _ => return Err(bad("boolean")),
            };
            return Ok(truth.to_string());
        }
        if let Some(n) = numeric(raw) {
            if n.minimum_scale() != 0 || n.truncated_coefficient_i64(0).is_none() {
                return Err(bad("boolean"));
            }
            return Ok((!n.is_zero()).to_string());
        }
        return Ok(value);
    }
    if matches!(name, "integer" | "bigint") {
        let n = if quoted {
            text.parse::<i64>().map_err(|_| bad(name))?
        } else {
            numeric(raw)
                .and_then(|n| n.round_to_i128_saturating().try_into().ok())
                .ok_or_else(|| bad(name))?
        };
        if name == "integer" && i32::try_from(n).is_err() {
            return Err(bad(name));
        }
        return Ok(n.to_string());
    }
    let nonfinite = || {
        report(
            SqlState::SQL_JSON_ITEM_CANNOT_BE_CAST_TO_TARGET_TYPE,
            format!("NaN or Infinity is not allowed for jsonpath item method .{name}()"),
        )
    };
    if name == "double" {
        let f = text.parse::<f64>().map_err(|_| bad("double precision"))?;
        if !f.is_finite() {
            return Err(if quoted && text.chars().any(|c| c.is_ascii_alphabetic()) {
                nonfinite()
            } else {
                bad("double precision")
            });
        }
        return Ok(f.to_string());
    }
    let mut n = Decimal::postgres_input(text).map_err(|_| bad("numeric"))?;
    if !n.is_finite() {
        return Err(nonfinite());
    }
    if name == "decimal" && !args.is_empty() {
        let int = |i: usize, name: &str| -> Result<i32> {
            args.get(i).and_then(literal).unwrap_or("0").parse().map_err(|_| report(
                SqlState::NUMERIC_VALUE_OUT_OF_RANGE,format!("{name} of jsonpath item method .decimal() is out of range for type integer")))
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
        let ty = sql_types::SqlType::numeric(precision as u16, scale as i16)
            .ok_or_else(|| bad("numeric"))?;
        n = n.rescale(scale, true).map_err(|_| bad("numeric"))?;
        if scale < 0 {
            if !n.is_zero()
                && n.to_sql_text().trim_start_matches('-').len() > (precision - scale) as usize
            {
                return Err(bad("numeric"));
            }
        } else {
            n = n.cast(&ty).map_err(|_| bad("numeric"))?;
        }
    }
    Ok(n.to_sql_text())
}

impl Context<'_> {
    pub(super) fn method(
        &self,
        value: &Item,
        name: &str,
        args: &[Expr],
        dest: &mut Items,
    ) -> Result<()> {
        let invalid = |what: &str| {
            report(
                SqlState::SQL_JSON_ITEM_CANNOT_BE_CAST_TO_TARGET_TYPE,
                format!("jsonpath item method .{name}() can only be applied to {what}"),
            )
        };
        let ty = kind(value);
        let v = match name {
            "type" => quote(value.datetime.map_or(ty, |dt| dt.name())),
            "size" if ty == "array" => pg::array_length(value)
                .map_err(|_| Error::InvalidText)?
                .to_string(),
            "size" if self.lax => "1".into(),
            "size" => return Err(invalid("an array")),
            "abs" | "floor" | "ceiling" => {
                let n = numeric(value).ok_or_else(|| invalid("a numeric value"))?;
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
                for (key, v) in pg::object_entries(value, pg::ObjectOutput::Jsonb)
                    .map_err(|_| Error::InvalidText)?
                {
                    let v = v.ok_or(Error::InvalidText)?;
                    self.push(
                        dest,
                        Item {
                            raw: format!(
                                r#"{{"id": {}, "key": {}, "value": {v}}}"#,
                                value.id,
                                quote(&key)
                            ),
                            id: {
                                let base = self.generated.get();
                                self.generated.set(base + 1);
                                base * 10_000_000_000
                            },
                            datetime: None,
                        },
                    )?;
                }
                return Ok(());
            }
            "string" => match ty {
                "string" => value.raw.clone(),
                "boolean" | "number" => quote(value),
                _ => return Err(invalid("a boolean, string, numeric, or datetime value")),
            },
            "boolean" | "integer" | "bigint" | "number" | "decimal" | "double" => {
                if !matches!(ty, "number" | "string") && !(name == "boolean" && ty == "boolean") {
                    return Err(invalid(if name == "boolean" {
                        "a boolean, string, or numeric value"
                    } else {
                        "a string or numeric value"
                    }));
                }
                convert(name, value, args)?
            }
            _ if ty != "string" => return Err(invalid("a string")),
            "date" | "datetime" | "time" | "time_tz" | "timestamp" | "timestamp_tz" => {
                let dt = datetime::parse(&unquote(value)?, name, args, self)?;
                return self.push(
                    dest,
                    Item {
                        raw: quote(&dt.text()),
                        datetime: Some(dt),
                        id: 0,
                    },
                );
            }
            _ => quote(&string_method(&unquote(value)?, name, args)?),
        };
        self.push(dest, v)
    }
}
