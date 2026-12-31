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
use sql_function::{
    conversion::convert_value, JsonInput, JsonPathInput, JsonResult, JsonVariables,
};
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
    column: Option<&str>,
    input: JsonPathInput<'_>,
    defaults: &'a [Expr],
    ty: &SqlType,
    ctx: EvalContext<'_>,
    eval: &Eval<'a, '_>,
) -> Result<ScalarValue, Error> {
    let on_empty = match sql_function::sql_json(opt, column, input, ty, ctx.functions)? {
        JsonResult::Value(v) => return Ok(v),
        JsonResult::OnEmpty => true,
        JsonResult::OnError => false,
    };
    let action = match if on_empty { opt.empty } else { opt.error } {
        Behavior::Implicit if opt.op == Operation::Exists => Behavior::False,
        Behavior::Implicit => Behavior::Null,
        action => action,
    };
    let response = if action == Behavior::Default {
        let index = usize::from(!on_empty && opt.empty == Behavior::Default);
        let expr = defaults.get(index).ok_or(Error::InvalidProgram)?;
        let value = default_value(opt, expr, ty, ctx, eval);
        if !ty.is_domain() && matches!(expr.kind(), PhysicalExprKind::Constant(_)) {
            return value;
        }
        value
    } else {
        sql_function::json_response(action, ty, ctx.functions).map_err(Error::from)
    };
    // ERROR ON ERROR also preserves the original cause when evaluating
    // ON EMPTY. There is no soft-error context in this mode.
    if opt.error == Behavior::Error {
        return response;
    }
    response.map_err(|error| {
        let error = if matches!(error, Error::InvalidProgram) {
            ctx.functions
                .services
                .take_domain_violation()
                .map_or(error, |report| Error::Function(Box::new(report)))
        } else {
            error
        };
        response_error(error, on_empty, action)
    })
}

// Only conversion and constraint failures acquire the clause context. Keep
// expression failures (e.g. division by zero), interruptions and limits intact.
fn response_error(error: Error, on_empty: bool, action: Behavior) -> Error {
    use sql_error::{Diagnostic, SqlState};
    let cause = crate::diagnostic::diagnostic(error.clone());
    if !matches!(
        cause.state,
        SqlState::INVALID_TEXT_REPRESENTATION
            | SqlState::STRING_DATA_RIGHT_TRUNCATION
            | SqlState::NUMERIC_VALUE_OUT_OF_RANGE
            | SqlState::INVALID_DATETIME_FORMAT
            | SqlState::DATETIME_FIELD_OVERFLOW
            | SqlState::STRING_DATA_LENGTH_MISMATCH
            | SqlState::NOT_NULL_VIOLATION
            | SqlState::CHECK_VIOLATION
    ) {
        return error;
    }
    let clause = if on_empty { "ON EMPTY" } else { "ON ERROR" };
    let mut report = Diagnostic::error(
        SqlState::DATATYPE_MISMATCH,
        format!(
            "could not coerce {clause} expression ({}) to the RETURNING type",
            action.keyword()
        ),
    );
    report.detail = Some(cause.message);
    Error::Function(Box::new(report))
}

// A typmod cast can lower to an immutable call over a binary coercion.
// Retain session functions, parameters and user-defined casts for execution.
fn constant_default(expr: &PhysicalExpr) -> bool {
    use sql_types::postgres::routines::Volatility;
    match expr.kind() {
        PhysicalExprKind::Constant(_) => true,
        PhysicalExprKind::Collate { input, .. } => constant_default(input),
        PhysicalExprKind::Convert { input } => {
            foldable_type(expr.result_type()) && constant_default(input)
        }
        PhysicalExprKind::Call {
            function,
            arguments,
            volatility: Volatility::Immutable,
            ..
        } => function.row_function().is_none() && arguments.iter().all(|arg| constant_default(arg)),
        _ => false,
    }
}

fn foldable_type(ty: &SqlType) -> bool {
    !ty.is_domain()
        && matches!(
            ty.builtin(),
            Some(
                Oid::INT2
                    | Oid::INT4
                    | Oid::INT8
                    | Oid::FLOAT4
                    | Oid::FLOAT8
                    | Oid::NUMERIC
                    | Oid::BOOL
                    | Oid::BIT
                    | Oid::VARBIT
                    | Oid::VARCHAR
                    | Oid::BPCHAR
                    | Oid::TEXT
            )
        )
}

impl PhysicalExpr {
    /// PostgreSQL folds immutable default expressions during planning, even
    /// when the path will match. Keep dynamic expressions and conversions
    /// that depend on the catalog or session in the selected branch.
    pub fn prepare_json_default(
        self: &Arc<Self>,
        opt: Options,
        ty: &SqlType,
    ) -> Result<Arc<Self>, Error> {
        if !constant_default(self) {
            return Ok(self.clone());
        }
        let value = self.evaluate(&[])?;
        let literal = Self::constant(value, self.result_type().clone());
        if !foldable_type(ty) || ty.oid() == Oid::TEXT {
            return Ok(literal);
        }
        let converted = crate::context::with_standalone_context(|ctx| {
            default_value(opt, &literal, ty, ctx, &|expr| {
                expr.evaluate_with_context(&[], ctx)
            })
        })?;
        Ok(Self::constant(converted, ty.clone()))
    }
}

fn default_value<'a>(
    opt: Options,
    expr: &'a Expr,
    ty: &SqlType,
    ctx: EvalContext<'_>,
    eval: &Eval<'a, '_>,
) -> Result<ScalarValue, Error> {
    let value = eval(expr)?;
    if expr.result_type() == ty {
        return Ok(value);
    }
    if ty.is_domain() || ty.is_named_enum() || ty.is_composite() || ty.record_element().is_some() {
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
        return Ok(ctx
            .functions
            .services
            .json_input(raw.as_deref().map_or(JsonInput::Null, JsonInput::Text), ty)?);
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
        if opt.omit_quotes && matches!(source, Oid::JSON | Oid::JSONB) && raw.starts_with('"') {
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

fn passing<'a>(
    vars: &'a Expr,
    ctx: EvalContext<'_>,
    eval: &Eval<'a, '_>,
) -> Result<JsonVariables, Error> {
    let mut result = JsonVariables::default();
    // The parser emits a constructor with literal keys for PASSING and
    // the constant empty object otherwise. Evaluate each SQL value once.
    if let PhysicalExprKind::Call { arguments, .. } = vars.kind() {
        for [key, expr] in arguments.as_chunks::<2>().0 {
            let key = eval(key)?;
            let name = key.as_bytes()?.ok_or(Error::InvalidProgram)?;
            let name = charset::decode_utf8(name).map_err(|_| Error::InvalidText)?;
            result.push(
                name.to_owned(),
                eval(expr)?,
                expr.result_type().base_type().oid(),
                ctx.functions,
            )?;
        }
    } else {
        // A subplan or projection may have materialized the constructor.
        return Ok(JsonVariables::packed(eval(vars)?));
    }
    Ok(result)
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
    let path = eval(path)?;
    let vars = passing(vars, ctx, eval)?;
    result(
        opt,
        None,
        vars.input(&document, &path),
        defaults,
        ty,
        ctx,
        eval,
    )
}

mod table;
pub(super) struct JsonRows(Source);

enum Source {
    Table(table::JsonTableRows),
    Query(sql_function::JsonPathRows),
}

impl JsonRows {
    pub(super) fn needs_outer(&self) -> bool {
        // Column paths and defaults can still refer to outer bindings.
        matches!(self.0, Source::Table(_))
    }

    pub fn next_row(
        &mut self,
        params: &[ScalarValue],
        ctx: EvalContext<'_>,
    ) -> Result<Option<Row>, Error> {
        match &mut self.0 {
            Source::Table(rows) => rows.next_row(params, ctx),
            Source::Query(rows) => Ok(rows.next_row(ctx.functions)?),
        }
    }
}

impl PhysicalExpr {
    pub(super) fn stream_json_rows(
        &self,
        inputs: &[ScalarValue],
        params: &[ScalarValue],
        ctx: EvalContext<'_>,
        reserve: &mut dyn FnMut(usize) -> bool,
    ) -> Result<Option<JsonRows>, Error> {
        let (function, arguments) = match self.kind() {
            PhysicalExprKind::Call {
                function,
                arguments,
                ..
            } => (function.row_function(), arguments.as_ref()),
            PhysicalExprKind::SessionCall {
                function,
                arguments,
                ..
            } => (Some(*function), arguments.as_slice()),
            _ => return Ok(None),
        };
        match function {
            Some(SessionFunction::JsonbPathQuery { tz }) => {
                let args = arguments
                    .iter()
                    .map(|arg| arg.evaluate_with_values(inputs, params, ctx))
                    .collect::<Result<Vec<_>, _>>()?;
                let rows = sql_function::JsonPathRows::open(&args, tz, ctx.functions, reserve)?;
                Ok(Some(JsonRows(Source::Query(rows))))
            }
            Some(SessionFunction::SqlJson(_)) => Ok(self
                .stream_json_table(params, ctx)?
                .map(|table| JsonRows(Source::Table(table)))),
            _ => Ok(None),
        }
    }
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
    use sql_types::postgres::sql_json::{Encoding, Shape};
    let fail = |state, msg| Error::Function(Box::new(Diagnostic::error(state, msg)));
    let duplicate = || {
        fail(
            SqlState::DUPLICATE_JSON_OBJECT_KEY_VALUE,
            "duplicate JSON object key value",
        )
    };
    let raw = if opt.op == Operation::Array {
        let mut out = String::from("[");
        for expr in args {
            let value = eval(expr)?;
            if opt.absent && value.is_null() {
                continue;
            }
            if out.len() > 1 {
                out.push_str(", ");
            }
            out.push_str(
                charset::decode_utf8(value.as_bytes()?.unwrap_or(b"null"))
                    .map_err(|_| Error::InvalidText)?,
            );
        }
        out.push(']');
        out
    } else if opt.op == Operation::Object {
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
                if ty.base_type().oid() == Oid::JSONB {
                    return Err(duplicate());
                }
                return Err(Error::Function(Box::new(Diagnostic::error(
                    SqlState::DUPLICATE_JSON_OBJECT_KEY_VALUE,
                    format!("duplicate JSON object key value: {name}"),
                ))));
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
        if opt.op == Operation::Parse && matches!(opt.encoding, Encoding::Utf16 | Encoding::Utf32) {
            let name = if opt.encoding == Encoding::Utf16 {
                "UTF16"
            } else {
                "UTF32"
            };
            return Err(Error::Function(Box::new(Diagnostic::error(
                SqlState::INVALID_PARAMETER_VALUE,
                format!(r#"invalid source encoding name "{name}""#),
            ))));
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
                r#"invalid byte sequence for encoding "UTF8": 0x00"#,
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
        return Ok(ctx
            .functions
            .services
            .json_input(JsonInput::Document(&raw), ty)?);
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
