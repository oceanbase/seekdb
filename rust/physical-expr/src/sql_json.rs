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
            if expr.result_type() == ty || value.is_null() {
                return Ok(value);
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

fn items(
    doc: &ScalarValue,
    path: ScalarValue,
    vars: &ScalarValue,
    strict: bool,
    ctx: EvalContext<'_>,
) -> Result<Row, Error> {
    let mut matches = Vec::new();
    sql_function::json_items(
        &[doc.clone(), path, vars.clone()],
        ctx.functions,
        strict,
        &mut |s| {
            matches.push(s);
            Ok(())
        },
    )?;
    Ok(matches)
}

struct Expansion<'a, 'b> {
    vars: ScalarValue,
    ctx: EvalContext<'b>,
    eval: &'b Eval<'a, 'b>,
    reserve: &'b mut dyn FnMut(usize) -> bool,
    rows: Vec<Row>,
}

impl<'a> Expansion<'a, '_> {
    fn expand(
        &mut self,
        doc: &ScalarValue,
        ordinal: usize,
        columns: &'a [Expr],
        offset: usize,
        row: &mut Row,
    ) -> Result<(), Error> {
        self.ctx
            .functions
            .control
            .check()
            .map_err(sql_function::FunctionError::from)?;
        let mut index = offset;
        let mut branches = Vec::new();
        for column in columns {
            let PhysicalExprKind::SessionCall {
                function: SessionFunction::SqlJson(opt),
                arguments,
                ..
            } = column.kind()
            else {
                return Err(Error::InvalidProgram);
            };
            let ty = column.result_type();
            match opt.op {
                Operation::Ordinality => row[index] = ScalarValue::bigint(ordinal as i64),
                Operation::Nested => {
                    let width = ty.record_fields().ok_or(Error::InvalidProgram)?.len();
                    branches.push((index, width, arguments));
                    index += width;
                    continue;
                }
                _ => {
                    let (path, defaults) = arguments.split_first().ok_or(Error::InvalidProgram)?;
                    row[index] = result(
                        *opt,
                        &[doc.clone(), (self.eval)(path)?, self.vars.clone()],
                        defaults,
                        ty,
                        self.ctx,
                        self.eval,
                    )?;
                }
            }
            index += 1;
        }
        // Siblings form a union. A parent survives once if no nested
        // pattern matched, with SQL NULL in all its descendant columns.
        let before = self.rows.len();
        for (start, width, branch) in branches {
            let (path, children) = branch.split_first().ok_or(Error::InvalidProgram)?;
            for (i, item) in items(doc, (self.eval)(path)?, &self.vars, false, self.ctx)?
                .iter()
                .enumerate()
            {
                self.expand(item, i + 1, children, start, row)?;
                row[start..start + width].fill(ScalarValue::NULL);
            }
        }
        if self.rows.len() == before {
            let bytes = row.len() * size_of::<ScalarValue>()
                + row
                    .iter()
                    .map(ScalarValue::retained_payload_bytes)
                    .sum::<usize>();
            if !(self.reserve)(bytes) {
                return Err(Error::SpillMemory);
            }
            self.rows.push(row.clone());
        }
        Ok(())
    }
}

pub(super) fn table<'a>(
    opt: Options,
    args: &'a [Expr],
    ty: &SqlType,
    ctx: EvalContext<'_>,
    reserve: &mut dyn FnMut(usize) -> bool,
    eval: &Eval<'a, '_>,
) -> Result<crate::evaluate::SetRows, Error> {
    let [doc, path, vars, columns @ ..] = args else {
        return Err(Error::InvalidProgram);
    };
    let width = ty.record_fields().ok_or(Error::InvalidProgram)?.len();
    let mut exp = Expansion {
        vars: eval(vars)?,
        ctx,
        eval,
        reserve,
        rows: Vec::new(),
    };
    let mut row = vec![ScalarValue::NULL; width];
    for (i, item) in items(
        &eval(doc)?,
        eval(path)?,
        &exp.vars,
        opt.error == Behavior::Error,
        ctx,
    )?
    .iter()
    .enumerate()
    {
        exp.expand(item, i + 1, columns, 0, &mut row)?;
    }
    Ok(Box::new(exp.rows.into_iter().map(Ok)))
}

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
        for pair in args.chunks_exact(2) {
            let key = eval(&pair[0])?;
            let name = key.as_bytes()?.ok_or_else(|| {
                fail(
                    SqlState::NULL_VALUE_NOT_ALLOWED,
                    "null value not allowed for object key",
                )
            })?;
            let name = std::str::from_utf8(name).map_err(|_| Error::InvalidText)?;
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
                std::str::from_utf8(value.as_bytes()?.unwrap_or(b"null"))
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
        if value.is_null() {
            return Ok(value);
        }
        let bytes = value.as_bytes()?.ok_or(Error::InvalidText)?;
        let text = std::str::from_utf8(bytes).map_err(|_| Error::InvalidText)?;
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
