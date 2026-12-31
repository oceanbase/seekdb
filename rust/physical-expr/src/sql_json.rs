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

//! Expression evaluation owns default expressions and row expansion. The
//! path engine owns item cardinality and SQL/JSON result conversion.
use crate::{Error, EvalContext, PhysicalExpr, PhysicalExprKind};
use sql_function::{conversion::convert_value, JsonResult};
use sql_types::{
    postgres::{
        routines::SessionFunction,
        sql_json::{Behavior, Operation, Options},
    },
    Oid, SqlType,
};
use std::sync::Arc;
use values::ScalarValue;

type Expr = Arc<PhysicalExpr>;
type Row = Vec<ScalarValue>;
type Eval<'a, 'b> = dyn Fn(&'a Expr) -> Result<ScalarValue, Error> + 'b;

fn result<'a>(
    opt: Options,
    values: &[ScalarValue],
    defaults: &'a [Expr],
    ty: &SqlType,
    ctx: EvalContext<'_>,
    eval: &Eval<'a, '_>,
) -> Result<ScalarValue, Error> {
    match sql_function::sql_json(opt, values, ty, ctx.functions)? {
        JsonResult::Value(v) => Ok(v),
        JsonResult::Default(index) => {
            let expr = defaults.get(index).ok_or(Error::InvalidProgram)?;
            let value = eval(expr)?;
            if expr.result_type() == ty {
                return Ok(value);
            }
            if ty.is_domain() || ty.is_named_enum() || ty.is_composite() {
                let raw = if value.is_null() {
                    None
                } else {
                    Some(crate::type_output(
                        &value,
                        expr.result_type()
                            .base_type()
                            .builtin()
                            .unwrap_or(Oid::TEXT),
                    )?)
                };
                return Ok(ctx.functions.services.json_input(raw.as_deref(), ty)?);
            }
            if value.is_null() {
                return Ok(value);
            }
            if ty.max_chars().is_some() || matches!(ty.oid(), Oid::BIT | Oid::VARBIT) {
                let source = expr
                    .result_type()
                    .base_type()
                    .builtin()
                    .unwrap_or(Oid::TEXT);
                let mut raw = crate::type_output(&value, source)?;
                if opt.omit_quotes
                    && matches!(source, Oid::JSON | Oid::JSONB)
                    && raw.starts_with('"')
                {
                    raw = json::postgres::unquote(&raw)
                        .map_err(|_| Error::InvalidText)?
                        .into_owned();
                }
                return Ok(sql_function::conversion::input_value(
                    Some(&ctx.functions),
                    raw,
                    ty,
                )?);
            }
            Ok(convert_value(
                &ctx.functions,
                value,
                expr.result_type(),
                ty,
            )?)
        }
    }
}

pub(super) fn scalar<'a>(
    opt: Options,
    args: &'a [Expr],
    ty: &SqlType,
    ctx: EvalContext<'_>,
    eval: &Eval<'a, '_>,
) -> Result<ScalarValue, Error> {
    if !matches!(
        opt.op,
        Operation::Exists | Operation::Value | Operation::Query
    ) {
        return construct(opt, args, ty, ctx, eval);
    }
    let [doc, path, vars, defaults @ ..] = args else {
        return Err(Error::InvalidProgram);
    };
    let document = eval(doc)?;
    if document.is_null() && !ty.is_domain() {
        return Ok(document);
    }
    result(
        opt,
        &[document, eval(path)?, eval(vars)?],
        defaults,
        ty,
        ctx,
        eval,
    )
}

mod table;
pub use table::JsonTableRows;

fn construct<'a>(
    opt: Options,
    args: &'a [Expr],
    ty: &SqlType,
    ctx: EvalContext<'_>,
    eval: &Eval<'a, '_>,
) -> Result<ScalarValue, Error> {
    use json::postgres as pg;
    use sql_error::{Diagnostic, SqlState};
    use sql_types::postgres::sql_json::Shape;
    let fail = |state, msg| Error::Function(Box::new(Diagnostic::error(state, msg)));
    let duplicate = || {
        fail(
            SqlState::DUPLICATE_JSON_OBJECT_KEY_VALUE,
            "duplicate JSON object key value",
        )
    };
    let raw = if opt.op == Operation::Object {
        let mut names = std::collections::HashSet::new();
        let mut out = String::from("{");
        for pair in args.as_chunks::<2>().0 {
            let key = eval(&pair[0])?;
            let name = key.as_bytes()?.ok_or_else(|| {
                fail(
                    SqlState::NULL_VALUE_NOT_ALLOWED,
                    "null value not allowed for object key",
                )
            })?;
            let name = charset::decode_utf8(name).map_err(|_| Error::InvalidText)?;
            if opt.unique && !names.insert(name.to_owned()) {
                return Err(duplicate());
            }
            let value = eval(&pair[1])?;
            if value.is_null() && opt.absent {
                continue;
            }
            if out.len() > 1 {
                out.push_str(", ")
            }
            out.push_str(name);
            out.push_str(" : ");
            out.push_str(
                charset::decode_utf8(value.as_bytes()?.unwrap_or(b"null"))
                    .map_err(|_| Error::InvalidText)?,
            );
        }
        out.push('}');
        out
    } else {
        let [arg] = args else {
            return Err(Error::InvalidProgram);
        };
        let value = eval(arg)?;
        if opt.op == Operation::ArrayQuery && value.is_null() {
            return Ok(sql_function::conversion::input_value(
                Some(&ctx.functions),
                "[]".into(),
                ty,
            )?);
        }
        if value.is_null() {
            return Ok(value);
        }
        let bytes = value.as_bytes()?.ok_or(Error::InvalidText)?;
        let text = charset::decode_utf8(bytes).map_err(|_| {
            fail(
                SqlState::CHARACTER_NOT_IN_REPERTOIRE,
                "invalid byte sequence for encoding UTF8",
            )
        })?;
        if text.as_bytes().contains(&0) {
            return Err(fail(
                SqlState::CHARACTER_NOT_IN_REPERTOIRE,
                "invalid byte sequence for encoding UTF8: 0x00",
            ));
        }
        if opt.op == Operation::IsJson {
            let first = text.trim_start().as_bytes().first();
            let shape = match opt.shape {
                Shape::Array => first == Some(&b'['),
                Shape::Object => first == Some(&b'{'),
                Shape::Scalar => !matches!(first, Some(b'{' | b'[')),
                Shape::Value => true,
            };
            return Ok(ScalarValue::boolean(
                shape
                    && if opt.unique {
                        pg::has_unique_keys(text).unwrap_or(false)
                    } else {
                        pg::validate(text).is_ok()
                    },
            ));
        }
        if opt.unique && matches!(pg::has_unique_keys(text), Ok(false)) {
            return Err(duplicate());
        }
        if opt.op == Operation::Serialize {
            sql_function::conversion::input_value(
                Some(&ctx.functions),
                text.into(),
                &Oid::JSON.sql_type(),
            )?;
        }
        text.to_owned()
    };
    if ty.is_domain() {
        return Ok(ctx.functions.services.json_input(Some(&raw), ty)?);
    }
    if ty.oid() == Oid::BYTEA {
        return Ok(ScalarValue::binary(raw.into_bytes().into()));
    }
    Ok(sql_function::conversion::input_value(
        Some(&ctx.functions),
        raw,
        ty,
    )?)
}
