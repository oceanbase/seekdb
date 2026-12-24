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

//! SQL/JSON PASSING parameters and cardinality. Both stored expressions
//! and ordinary expressions use the same path evaluator.
use super::super::cast;
use super::*;
use crate::{FunctionContext, JsonPathOutput};
use sql_types::{
    postgres::sql_json::{Behavior, PathFunction, PathSpec, Wrapper},
    SqlType,
};

impl Context<'_> {
    pub(super) fn passing_item(&self, name: &str) -> Result<Item> {
        for (i, pair) in self.passing.chunks_exact(2).enumerate() {
            if input(&pair[0].0)? != name {
                continue;
            }
            let (v, ty) = &pair[1];
            let id = (i as u64 + 1) * 10_000_000_000;
            if v.is_null() {
                return Ok("null".to_owned().into());
            }
            if *ty == Oid::TIMESTAMPTZ {
                let micros = v.as_i64()?.ok_or(Error::TypeMismatch)?;
                if let Some(infinity) = values::Temporal::timestamp_infinity(micros) {
                    return Ok(quote(infinity).into());
                }
                let dt = datetime::Value::utc(micros)?;
                return Ok(Item {
                    raw: quote(&dt.text()),
                    datetime: Some(dt),
                    id,
                });
            }
            return Ok(Item {
                raw: input(v)?.to_owned(),
                datetime: None,
                id,
            });
        }
        Err(report(
            SqlState::UNDEFINED_OBJECT,
            format!(r#"could not find jsonpath variable "{name}""#),
        ))
    }
}

/// JSON_VALUE casts datetime scalars through SQL. JSON_QUERY and JSON
/// return types retain the JSON representation, including the UTC offset.
pub fn sql_path_item(
    spec: PathSpec,
    args: &[(ScalarValue, Oid)],
    ty: &SqlType,
    ctx: FunctionContext<'_>,
    warn: &dyn Fn(String),
) -> Result<Option<String>> {
    let [(doc, _), (path, _), vars @ ..] = args else {
        return Err(Error::InvalidProgram);
    };
    let inputs = [
        doc.clone(),
        path.clone(),
        output("{}")?,
        ScalarValue::boolean(false),
    ];
    let exists = spec.function == PathFunction::Exists;
    let mut items = execute(
        &inputs,
        true,
        ctx.control,
        ctx.services,
        warn,
        if exists { Mode::Exists } else { Mode::Query },
        vars,
    )?
    .0
    .ok_or(Error::InvalidProgram)?
    .values;
    if exists {
        return Ok(Some((!items.is_empty()).to_string()));
    }
    if items.is_empty() {
        return Ok(None);
    }
    if spec.function == PathFunction::Value {
        if items.len() != 1 || items[0].starts_with(['[', '{']) {
            return Err(report(
                SqlState::SQL_JSON_SCALAR_REQUIRED,
                "JSON path expression in JSON_VALUE must return single scalar item",
            ));
        }
        if !matches!(ty.base_type().oid(), Oid::JSON | Oid::JSONB) {
            if let Some(instant) = items[0].datetime.and_then(|d| d.instant()) {
                let mut oid = Oid::TIMESTAMPTZ;
                let mut n = instant;
                if ty.base_type().oid() == Oid::TIMESTAMP {
                    let offset = ctx
                        .services
                        .time_zone()
                        .map(|z| {
                            z.offset_at_utc(sql_types::postgres::timestamp::unix_seconds(instant))
                        })
                        .transpose()?
                        .unwrap_or(0);
                    n = instant
                        .checked_add(i64::from(offset) * 1_000_000)
                        .ok_or(Error::InvalidTemporal)?;
                    oid = Oid::TIMESTAMP;
                }
                let v = ScalarValue::bigint(n);
                let text = cast::render(Some(&ctx), v.view(&oid.sql_type())?, oid)?;
                return Ok(Some(quote(&text)));
            }
        }
    } else if spec.wrapper == Wrapper::Always
        || (spec.wrapper == Wrapper::Conditional && items.len() > 1)
    {
        return Ok(Some(format!(
            "[{}]",
            items
                .into_iter()
                .map(|x| x.raw)
                .collect::<Vec<_>>()
                .join(", ")
        )));
    } else if items.len() != 1 {
        let mut d=Diagnostic::error(SqlState::MORE_THAN_ONE_SQL_JSON_ITEM,"JSON path expression in JSON_QUERY must return single item when no wrapper is requested");
        d.hint = Some("Use the WITH WRAPPER clause to wrap SQL/JSON items into an array.".into());
        return Err(Error::Function(Box::new(d)));
    }
    Ok(items.pop().map(|i| i.raw))
}

/// CHECK constraints and immutable index expressions may run without
/// a session. Use the built-in type input functions in that case.
pub(crate) fn stored_path(
    spec: PathSpec,
    args: &[(ScalarValue, Oid)],
    ty: &SqlType,
    ctx: FunctionContext<'_>,
) -> Result<JsonPathOutput> {
    use JsonPathOutput::{Default, Value};
    if args.iter().take(2).any(|(v, _)| v.is_null()) {
        return Ok(Value(ScalarValue::NULL));
    }
    let convert = |raw: String| -> Result<ScalarValue> {
        let scalar = spec.function == PathFunction::Value;
        if scalar && raw == "null" {
            return Ok(ScalarValue::NULL);
        }
        let strip = spec.omit_quotes || (scalar && !matches!(ty.oid(), Oid::JSON | Oid::JSONB));
        let raw = if strip && raw.starts_with('"') {
            unquote(&raw)?
        } else {
            raw
        };
        cast::input_value(Some(&ctx), raw, ty)
    };
    let result =
        sql_path_item(spec, args, ty, ctx, &|_| {}).and_then(|item| item.map(convert).transpose());
    let (behavior, empty) = match result {
        Ok(Some(v)) => return Ok(Value(v)),
        Ok(None) => (spec.empty, true),
        Err(e) if spec.error == Behavior::Error || !soft(&e) => return Err(e),
        Err(_) => (spec.error, false),
    };
    Ok(match behavior {
        Behavior::Default => {
            Default(spec.inputs() + usize::from(!empty && spec.empty == Behavior::Default))
        }
        Behavior::Error => {
            return Err(report(
                SqlState::NO_SQL_JSON_ITEM,
                "no SQL/JSON item found for specified path",
            ))
        }
        Behavior::True | Behavior::False => Value(ScalarValue::boolean(behavior == Behavior::True)),
        Behavior::Array => Value(convert("[]".into())?),
        Behavior::Object => Value(convert("{}".into())?),
        Behavior::Null | Behavior::Unknown => Value(ScalarValue::NULL),
    })
}
