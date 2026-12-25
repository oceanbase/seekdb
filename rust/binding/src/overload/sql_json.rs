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

//! Resolve SQL/JSON inputs before choosing an output type. JSON constructors
//! must preserve untyped keys and the distinction between SQL and JSON null.
use super::{
    bind_json_rows, builtin_declaration, cast_type_oid, coerce, Builtins, Coercion, Diagnostic,
    Expr, Function, InputType, Oid, SqlState,
};
use parser::Node;
use sql_types::postgres::sql_json::SqlJson;

fn encoding(node: &Node, target: Oid, input: bool) -> error::Result<()> {
    let Some((at, Some(enc))) = node.json_format() else {
        return Ok(());
    };
    let name = String::from_utf8_lossy(enc.as_text()).to_ascii_lowercase();
    if !matches!(name.as_str(), "utf8" | "utf16" | "utf32") {
        return Err(Diagnostic::error(
            SqlState::INVALID_PARAMETER_VALUE,
            format!("unrecognized JSON encoding: {name}"),
        )
        .at_offset(enc.span().start)
        .into());
    }
    if target != Oid::BYTEA {
        let (state, message) = if input {
            (SqlState::DATATYPE_MISMATCH, "JSON ENCODING clause is only allowed for bytea input type")
        } else {
            (SqlState::FEATURE_NOT_SUPPORTED, "cannot set JSON encoding for non-bytea output types")
        };
        return Err(Diagnostic::error(state, message).at_offset(at).into());
    }
    if name != "utf8" {
        let mut d = Diagnostic::error(SqlState::FEATURE_NOT_SUPPORTED, "unsupported JSON encoding")
            .at_offset(at);
        d.diagnostic.hint = Some("Only UTF8 JSON encoding is supported.".into());
        return Err(d.into());
    }
    Ok(())
}

fn returning_type(
    catalog: &dyn Builtins,
    oid: Oid,
    name: &str,
    modifiers: &[Node],
) -> error::Result<sql_types::SqlType> {
    let result = if oid.is_builtin() {
        let sizes = modifiers
            .iter()
            .map(|m| {
                std::str::from_utf8(m.as_text())
                    .ok()
                    .and_then(|s| s.parse::<i32>().ok())
                    .ok_or_else(sql_error::invalid_row)
            })
            .collect::<error::Result<Vec<_>>>()?;
        builtin_declaration(oid, name, &sizes)?
    } else {
        catalog.declaration(oid)?
    };
    Ok(result)
}

mod path;
mod table;

pub(crate) fn bind(
    catalog: &dyn Builtins,
    tables: &crate::Scope<'_>,
    node: &Node,
    mut values: Vec<Expr>,
) -> error::Result<Expr> {
    let (op, args) = node.sql_json().ok_or_else(sql_error::invalid_row)?;
    if let SqlJson::Table(table) = op {
        return table::bind(catalog,node,table,args,values);
    }
    if let SqlJson::Path(spec) = op {
        return path::bind_path(catalog, node, spec, args, values);
    }
    if let SqlJson::ArrayQuery { .. } = op {
        let ty = values
            .first()
            .and_then(Expr::sql_type)
            .ok_or_else(sql_error::unsupported)?;
        let empty = crate::scalar::text_literal(
            b"[]".to_vec().into(),
            Oid::TEXT
                .sql_type()
                .text_collation()
                .ok_or_else(sql_error::invalid_row)?,
            query::LiteralForm::Text,
        )
        .ok_or_else(sql_error::invalid_row)?;
        if ty.max_chars().is_some() {
            values.push(Expr::Call {
                function: Function::SqlJson(SqlJson::Array { absent: true }),
                operands: Box::default(),
                return_type: ty.clone(),
                nullable: false,
                sql: None,
            });
        } else {
            values.push(coerce(catalog, empty, ty.clone(), Coercion::Assignment)?);
        }
        return Ok(Expr::Call {
            function: Function::SqlJson(op),
            operands: values.into(),
            return_type: ty,
            nullable: false,
            sql: None,
        });
    }
    if !op.accepts_arity(values.len()) {
        return Err(sql_error::invalid_row());
    }
    let pos = crate::boolean::offset(node);
    let multiple = matches!(op, SqlJson::Array { .. } | SqlJson::Object { .. });
    let mut inferred = Oid::JSON;
    for (i, value) in values.iter_mut().enumerate() {
        let key = matches!(op, SqlJson::Object { .. }) && i % 2 == 0;
        if matches!(
            InputType::of(value),
            InputType::String(_) | InputType::Null | InputType::Parameter(_)
        ) && !key
        {
            let target = if matches!(op, SqlJson::Parse { unique: false } | SqlJson::Serialize) {
                Oid::JSON
            } else {
                Oid::TEXT
            };
            *value = coerce(
                catalog,
                std::mem::replace(value, Expr::Null),
                target.sql_type(),
                Coercion::Explicit,
            )?;
        }
        let Some(ty) = value.sql_type() else { continue };
        let oid = ty.base_type().oid();
        if oid == Oid::JSONB && !key {
            inferred = Oid::JSONB;
        }
        if multiple || op == SqlJson::Scalar {
            continue;
        }
        // A base type can use text storage without any implicit text cast.
        // Domains, in contrast, are checked by their base type.
        if !ty.oid().is_builtin() && catalog.is_base_definition(ty.oid())? {
            let name = catalog.type_label(ty.oid())?;
            let at = crate::boolean::offset(&args[i]);
            if catalog.preference(ty.oid())?.0 != b'S' {
                return Err(Diagnostic::error(
                    SqlState::DATATYPE_MISMATCH,
                    format!("cannot use type {name} in IS JSON predicate"),
                )
                .at_offset(at)
                .into());
            }
            if !catalog
                .cast(ty.oid(), Oid::TEXT)?
                .is_some_and(|c| c.context == Coercion::Implicit)
            {
                return Err(Diagnostic::error(
                    SqlState::CANNOT_COERCE,
                    format!("cannot cast type {name} to text"),
                )
                .at_offset(at)
                .into());
            }
            *value = coerce(
                catalog,
                std::mem::replace(value, Expr::Null),
                Oid::TEXT.sql_type(),
                Coercion::Implicit,
            )?;
            continue;
        }
        let string = matches!(
            oid,
            Oid::TEXT | Oid::BPCHAR | Oid::VARCHAR | Oid::NAME | Oid::BYTEA
        );
        if matches!(op, SqlJson::Format { .. }) {
            encoding(node, oid, true)?;
        }
        if matches!(op, SqlJson::Parse { unique: true }) && !string {
            return Err(Diagnostic::error(
                SqlState::DATATYPE_MISMATCH,
                "cannot use non-string types with WITH UNIQUE KEYS clause",
            )
            .at_offset(pos)
            .into());
        }
        if !string && !matches!(oid, Oid::JSON | Oid::JSONB) {
            let name = catalog.type_label(ty.oid())?;
            let (code, msg, at) = match op {
                SqlJson::Is { .. } => (
                    SqlState::DATATYPE_MISMATCH,
                    format!("cannot use type {name} in IS JSON predicate"),
                    pos,
                ),
                SqlJson::Format { .. } => (
                    SqlState::DATATYPE_MISMATCH,
                    "cannot use non-string types with explicit FORMAT JSON clause".to_owned(),
                    node.json_format().map_or(pos, |f| f.0),
                ),
                _ => (
                    SqlState::CANNOT_COERCE,
                    format!("cannot cast type {name} to json"),
                    crate::boolean::offset(&args[i]),
                ),
            };
            return Err(Diagnostic::error(code, msg).at_offset(at).into());
        }
    }
    let mut result = match op {
        SqlJson::Is { .. } => Oid::BOOL,
        SqlJson::Serialize => Oid::TEXT,
        SqlJson::Object { .. } | SqlJson::Array { .. } | SqlJson::Format { .. } => inferred,
        _ => Oid::JSON,
    }
    .sql_type();
    if let Some((schema, name, modifiers)) = node.json_returning() {
        let oid = cast_type_oid(catalog, schema, name)?;
        result = returning_type(catalog, oid, name, modifiers)?;
        encoding(node, result.base_type().oid(), false)?;
        if op == SqlJson::Serialize
            && !matches!(
                result.base_type().oid(),
                Oid::TEXT | Oid::BYTEA | Oid::VARCHAR | Oid::BPCHAR
            )
        {
            let mut d = Diagnostic::error(
                SqlState::DATATYPE_MISMATCH,
                format!(
                    "cannot use type {} in RETURNING clause of JSON_SERIALIZE()",
                    catalog.type_label(oid)?
                ),
            );
            d.hint = Some("Try returning a string type or bytea.".into());
            return Err(d.into());
        }
    }
    let mut expr = Expr::Call {
        function: Function::SqlJson(op),
        operands: values.into(),
        return_type: result.base_type().clone(),
        sql: None,
        nullable: !multiple,
    };
    if multiple || op == SqlJson::Scalar {
        bind_json_rows(tables, &mut expr)?;
    }
    if result.is_domain() {
        expr = super::call(Function::DomainCast(result.oid(), None), vec![expr], result)?;
    }
    Ok(expr)
}
