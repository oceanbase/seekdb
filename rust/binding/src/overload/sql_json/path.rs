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

//! SQL/JSON context and path coercions are independent from RETURNING.
use super::*;
use sql_types::postgres::sql_json::{Behavior, PathFunction, PathSpec, Wrapper};

pub(super) fn check_behavior(
    node: &Node,
    spec: PathSpec,
    empty: bool,
    column: Option<&str>,
) -> error::Result<()> {
    use Behavior::*;
    let Some(offset) = node.json_behavior_offset(empty) else {
        return Ok(());
    };
    let behavior = if empty { spec.empty } else { spec.error };
    let (valid, allowed) = match spec.function {
        PathFunction::Exists => (
            matches!(behavior, Error | True | False | Unknown),
            "ERROR, TRUE, FALSE, or UNKNOWN",
        ),
        PathFunction::Value => (
            matches!(behavior, Error | Null | Default),
            "ERROR, NULL, or DEFAULT expression",
        ),
        PathFunction::Query => (
            matches!(behavior, Error | Null | Array | Object | Default),
            "ERROR, NULL, EMPTY ARRAY, EMPTY OBJECT, or DEFAULT expression",
        ),
    };
    if valid {
        return Ok(());
    }
    let clause = if empty { "EMPTY" } else { "ERROR" };
    let suffix = column
        .map(|name| format!(" for column \"{name}\""))
        .unwrap_or_default();
    let mut d = Diagnostic::error(
        SqlState::SYNTAX_ERROR,
        format!("invalid ON {clause} behavior{suffix}"),
    )
    .at_offset(offset);
    let name = if column.is_some() {
        match spec.function {
            PathFunction::Value => "scalar columns",
            PathFunction::Query => "formatted columns",
            PathFunction::Exists => "EXISTS columns",
        }
        .to_owned()
    } else {
        format!("{}()", SqlJson::Path(spec).name().to_ascii_uppercase())
    };
    d.diagnostic.detail = Some(format!(
        "Only {allowed} is allowed in ON {clause} for {name}."
    ));
    Err(d.into())
}

fn references_column(expr: &Expr) -> bool {
    matches!(expr, Expr::Column(_)) || expr.any_child(references_column)
}

fn check_default(value: &Expr, source: &Node) -> error::Result<()> {
    let message = if source.contains_subquery()
        || value.contains_aggregate()
        || value.contains_window()
    {
        "can only specify a constant, non-aggregate function, or operator expression for DEFAULT"
    } else if references_column(value) {
        "DEFAULT expression must not contain column references"
    } else if value.contains_set_returning_call() {
        "DEFAULT expression must not return a set"
    } else {
        return Ok(());
    };
    Err(Diagnostic::error(SqlState::DATATYPE_MISMATCH, message)
        .at_offset(source.span().start)
        .into())
}

pub(super) fn bind_path(
    catalog: &dyn Builtins,
    node: &Node,
    mut spec: PathSpec,
    args: &[Node],
    mut values: Vec<Expr>,
) -> error::Result<Expr> {
    if values.len() != spec.arity() || values.len() != args.len() {
        return Err(sql_error::invalid_row());
    }
    check_behavior(node, spec, true, None)?;
    check_behavior(node, spec, false, None)?;
    for (value, source) in values.iter().zip(args).skip(spec.inputs()) {
        check_default(value, source)?;
    }
    if spec.omit_quotes && spec.wrapper != Wrapper::None {
        return Err(Diagnostic::error(
            SqlState::SYNTAX_ERROR,
            "SQL/JSON QUOTES behavior must not be specified when WITH WRAPPER is used",
        )
        .at_offset(node.span().start)
        .into());
    }
    if let Some((at, _)) = node.json_format() {
        if spec.function == PathFunction::Value {
            return Err(Diagnostic::error(
                SqlState::SYNTAX_ERROR,
                "cannot specify FORMAT JSON in RETURNING clause of JSON_VALUE()",
            )
            .at_offset(at)
            .into());
        }
    }
    let result = if let Some((schema, name, mods)) = node.json_returning() {
        let target = CastTarget::resolve(catalog, schema, name, mods)?;
        if target.oid.pseudo() {
            return Err(Diagnostic::error(
                SqlState::FEATURE_NOT_SUPPORTED,
                "returning pseudo-types is not supported in SQL/JSON functions",
            )
            .into());
        }
        returning_type(catalog, target)?
    } else {
        match spec.function {
            PathFunction::Value => Oid::TEXT,
            PathFunction::Query => Oid::JSONB,
            PathFunction::Exists => Oid::BOOL,
        }
        .sql_type()
    };
    encoding(node, result.base_type().oid(), false)?;
    if let InputType::String(raw) = InputType::of(&values[1]) {
        let vars = values[2..spec.inputs()]
            .chunks_exact(2)
            .filter_map(|pair| {
                let InputType::String(name) = InputType::of(&pair[0]) else {
                    return None;
                };
                Some((
                    std::str::from_utf8(name).ok()?,
                    pair[1].sql_type()?.base_type().oid(),
                ))
            })
            .collect::<Vec<_>>();
        if let Ok(path) = std::str::from_utf8(raw) {
            spec.mutable = sql_function::path_is_mutable(path, &vars);
        }
    }
    for (i, expr) in values.iter_mut().enumerate() {
        let ty = expr.sql_type();
        let oid = ty.as_ref().map(|t| t.base_type().oid());
        let unknown = matches!(
            InputType::of(expr),
            InputType::String(_) | InputType::Null | InputType::Parameter(_)
        );
        if i >= spec.inputs()
            && result.base_type().oid() == Oid::BIT
            && matches!(oid, Some(Oid::INT2 | Oid::INT4 | Oid::INT8))
        {
            let source = catalog.type_label(oid.ok_or_else(sql_error::invalid_row)?)?;
            let mut d = Diagnostic::error(
                SqlState::CANNOT_COERCE,
                format!("cannot cast behavior expression of type {source} to bit"),
            )
            .at_offset(args[i].span().start);
            d.diagnostic.hint =
                Some("You will need to explicitly cast the expression to type bit.".into());
            return Err(d.into());
        }
        let target = match i {
            0 => Oid::JSONB,
            1 => {
                if !unknown
                    && !matches!(
                        oid,
                        Some(Oid::JSONPATH | Oid::TEXT | Oid::VARCHAR | Oid::BPCHAR)
                    )
                {
                    let label = catalog.type_label(oid.ok_or_else(sql_error::unsupported)?)?;
                    return Err(Diagnostic::error(
                        SqlState::DATATYPE_MISMATCH,
                        format!(
                            "JSON path expression must be of type jsonpath, not of type {label}"
                        ),
                    )
                    .at_offset(crate::boolean::offset(&args[i]))
                    .into());
                }
                Oid::JSONPATH
            }
            _ if unknown => Oid::TEXT,
            _ => continue,
        };
        if unknown && i < 2 {
            super::super::validate_literal(expr, target, -1, Some(args[i].span().start), None)?;
        }
        if unknown || oid != Some(target) {
            *expr = coerce(
                catalog,
                std::mem::replace(expr, Expr::Null),
                target.sql_type(),
                Coercion::Explicit,
            )?;
        }
    }
    normalize_constants(&mut values[..2]);
    Ok(Expr::Call {
        function: Function::SqlJson(SqlJson::Path(spec)),
        operands: values.into(),
        return_type: result,
        sql: None,
        nullable: true,
    })
}

pub(super) fn normalize_constants(fields: &mut [Expr]) {
    // Store typed constants in their PostgreSQL output form. Expressions
    // such as a dynamically assembled path must still be evaluated at runtime.
    for field in fields {
        let Expr::Call {
            function: Function::Cast | Function::CatalogCast { .. },
            operands,
            return_type,
            ..
        } = field
        else {
            continue;
        };
        let [Expr::Literal(literal)] = operands.as_mut() else {
            continue;
        };
        let oid = return_type.oid();
        if !matches!(oid, Oid::JSONB | Oid::JSONPATH) || literal.form != query::LiteralForm::Text {
            continue;
        }
        let Ok(raw) = std::str::from_utf8(&literal.bytes) else {
            continue;
        };
        if let Ok(value) = sql_function::conversion::postgres_input(raw.to_string(), oid, -1) {
            if let Ok(Some(bytes)) = value.as_bytes() {
                literal.bytes = bytes.into();
                // Quoted member names and JSON punctuation can grow beyond
                // the source literal width during normalization.
                literal.return_type = Oid::TEXT.sql_type();
            }
        }
    }
}
