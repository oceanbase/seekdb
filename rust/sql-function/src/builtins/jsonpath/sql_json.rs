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

//! SQL/JSON consumes the same path item sequence for scalar calls and columns.
//! A DEFAULT result selects an unevaluated child in the physical expression.
use super::*;
use crate::conversion::input_value;
use sql_types::{
    postgres::sql_json::{Behavior, Operation, Options, Wrapper},
    SqlType,
};

pub enum JsonResult {
    Value(ScalarValue),
    Default(usize),
}

fn recoverable(e: &Error) -> bool {
    soft(e)
        || matches!(
            e,
            Error::InvalidText
                | Error::InvalidIntegerText
                | Error::InvalidTemporal
                | Error::TemporalFieldOverflow
                | Error::SignedOutOfRange { .. }
                | Error::InvalidIntegerLiteral(..)
                | Error::InputOutOfRange
                | Error::FloatOutOfRange
                | Error::Decimal(_)
                | Error::StringTooLong
        )
}

pub fn json_items(
    args: &[ScalarValue],
    context: FunctionContext<'_>,
    strict: bool,
    push: &mut dyn FnMut(ScalarValue) -> Result<()>,
) -> Result<()> {
    if args.iter().any(ScalarValue::is_null) {
        return Ok(());
    }
    let [doc, path, vars] = args else {
        return Err(Error::InvalidProgram);
    };
    let args = [
        doc.clone(),
        path.clone(),
        vars.clone(),
        ScalarValue::boolean(!strict),
    ];
    run(&args, context, Mode::Documents(push), true).map(|_| ())
}

fn typed(raw: String, ty: &SqlType, ctx: FunctionContext<'_>) -> Result<ScalarValue> {
    let raw = match (ty.base_type().oid(), raw.as_str()) {
        (Oid::INT2 | Oid::INT4 | Oid::INT8, "true") => "1".into(),
        (Oid::INT2 | Oid::INT4 | Oid::INT8, "false") => "0".into(),
        _ => raw,
    };
    let base = ty.base_type();
    let value = input_value(Some(&ctx), raw, base)?;
    if ty.is_domain() {
        ctx.services.call_typed(
            sql_types::postgres::routines::SessionFunction::DomainInput(ty.oid(), None),
            &[value],
            ty,
        )
    } else {
        Ok(value)
    }
}

fn sequence(
    opt: Options,
    args: &[ScalarValue],
    ty: &SqlType,
    ctx: FunctionContext<'_>,
) -> Result<Option<ScalarValue>> {
    let [doc, path, vars] = args else {
        return Err(Error::InvalidProgram);
    };
    if args.iter().any(ScalarValue::is_null) {
        return Ok(Some(ScalarValue::NULL));
    }
    if opt.op == Operation::Exists {
        let found = run(
            &[
                doc.clone(),
                path.clone(),
                vars.clone(),
                ScalarValue::boolean(false),
            ],
            ctx,
            Mode::Exists,
            true,
        )?;
        return if ty.oid() == Oid::BOOL {
            Ok(Some(found))
        } else {
            typed(
                if found.as_i64()? == Some(1) {
                    "true"
                } else {
                    "false"
                }
                .into(),
                ty,
                ctx,
            )
            .map(Some)
        };
    }
    let mut raw = String::new();
    let mut count = 0;
    let mut append = |value: &str| {
        count += 1;
        if count == 1 || opt.wrapper != Wrapper::Without {
            if count > 1 {
                raw.push_str(", ")
            }
            raw.push_str(value);
        }
        Ok(())
    };
    run(&[doc.clone(),path.clone(),vars.clone(),ScalarValue::boolean(false)],ctx,Mode::Rows(&mut append),true)?;
    if count == 0 {
        return Ok(None);
    }
    let scalar = !raw.starts_with(['[', '{']);
    if opt.op == Operation::Value {
        if count != 1 || !scalar {
            return Err(fail(
                SqlState::SQL_JSON_SCALAR_REQUIRED,
                "JSON path expression in JSON_VALUE must return single scalar item",
            ));
        }
        if raw == "null" {
            return Ok(Some(ScalarValue::NULL));
        }
    } else if opt.wrapper == Wrapper::Unconditional
        || opt.wrapper == Wrapper::Conditional && (count > 1 || scalar)
    {
        raw.insert(0, '[');
        raw.push(']');
    } else if count != 1 {
        return Err(fail(SqlState::MORE_THAN_ONE_SQL_JSON_ITEM,"JSON path expression in JSON_QUERY must return single item when no wrapper is requested"));
    }
    if (opt.op == Operation::Value || opt.omit_quotes) && raw.starts_with('"') {
        raw = decode(&raw)?;
    }
    typed(raw, ty, ctx).map(Some)
}

pub fn sql_json(
    opt: Options,
    args: &[ScalarValue],
    ty: &SqlType,
    ctx: FunctionContext<'_>,
) -> Result<JsonResult> {
    let result = sequence(opt, args, ty, ctx);
    let (behavior, index, error) = match result {
        Ok(Some(v)) => return Ok(JsonResult::Value(v)),
        Ok(None) => (opt.empty, 0, None),
        Err(e) if recoverable(&e) => (
            opt.error,
            usize::from(opt.empty == Behavior::Default),
            Some(e),
        ),
        Err(e) => return Err(e),
    };
    let value = match behavior {
        Behavior::Default => return Ok(JsonResult::Default(index)),
        Behavior::Error => {
            return Err(error.unwrap_or_else(|| {
                fail(
                    SqlState::NO_SQL_JSON_ITEM,
                    "no SQL/JSON item found for specified path",
                )
            }))
        }
        Behavior::True => typed("true".into(), ty, ctx)?,
        Behavior::False | Behavior::Implicit if opt.op == Operation::Exists => {
            typed("false".into(), ty, ctx)?
        }
        Behavior::EmptyArray => typed("[]".into(), ty, ctx)?,
        Behavior::EmptyObject => typed("{}".into(), ty, ctx)?,
        _ => ScalarValue::NULL,
    };
    Ok(JsonResult::Value(value))
}
