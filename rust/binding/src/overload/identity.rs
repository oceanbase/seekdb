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

//! Resolve names in constant regtype and regproc inputs on the binding snapshot.
use super::{Expr, Oid, Builtins, Diagnostic, LiteralForm, SqlState};

pub(super) fn literal(catalog: &dyn Builtins, expr: &Expr, to: Oid) -> error::Result<Option<Oid>> {
    let Expr::Literal(literal) = expr else {
        return Ok(None);
    };
    if literal.form != LiteralForm::Text {
        return Ok(None);
    }
    let raw = std::str::from_utf8(&literal.bytes).map_err(|_| sql_error::invalid_row())?;
    if matches!(to, Oid::REGTYPE | Oid::REGPROC | Oid::REGPROCEDURE) && raw.trim().parse::<i64>().is_ok() {
        return Ok(None);
    }
    reg_input(catalog, to, raw).map(Some)
}

pub fn reg_input(catalog: &dyn Builtins, ty: Oid, raw: &str) -> error::Result<Oid> {
    let raw = raw.trim();
    if let Ok(id) = raw.parse::<u32>() {
        return Ok(Oid(id));
    }
    let unknown = if matches!(ty, Oid::REGOPER | Oid::REGOPERATOR) { "0" } else { "-" };
    if raw == unknown {
        return Ok(Oid::INVALID);
    }
    match ty {
        Oid::REGCLASS => catalog.regclass_input(raw),
        Oid::REGTYPE => regtype_input(catalog, raw),
        Oid::REGPROC => procedure_name_input(catalog, raw),
        Oid::REGPROCEDURE => procedure_input(catalog, raw),
        Oid::REGCONFIG => sql_types::postgres::SearchConfig::parse_oid(raw).map(Oid)
            .ok_or_else(|| Diagnostic::error(SqlState::UNDEFINED_OBJECT,
                format!(r#"text search configuration "{raw}" does not exist"#)).into()),
        _ => catalog.registered_object(ty, raw),
    }
}

fn function_lookup<T>(result: error::Result<T>, raw: &str) -> error::Result<T> {
    result.map_err(|err| {
        if matches!(err.downcast_ref::<::catalog::Error>(), Some(::catalog::Error::SchemaNotFound)) {
            return Diagnostic::error(SqlState::UNDEFINED_FUNCTION, format!(r#"function "{raw}" does not exist"#)).into();
        }
        err
    })
}

pub fn procedure_name_input(catalog: &dyn Builtins, raw: &str) -> error::Result<Oid> {
    let (schema, unqualified) = parser::postgres_object_name(raw).ok_or_else(sql_error::syntax)?;
    match function_lookup(catalog.procedure_oids(schema.as_deref(), &unqualified), raw)?.as_slice() {
        [oid] => Ok(*oid),
        [] => Err(Diagnostic::error(
            SqlState::UNDEFINED_FUNCTION,
            format!("function \"{raw}\" does not exist"),
        )
        .into()),
        _ => Err(Diagnostic::error(
            SqlState::AMBIGUOUS_FUNCTION,
            format!("more than one function named \"{raw}\""),
        )
        .into()),
    }
}

pub fn procedure_input(catalog: &dyn Builtins, raw: &str) -> error::Result<Oid> {
    let (function, params) = signature(raw)?;
    let (schema, function) = parser::postgres_object_name(function.trim()).ok_or_else(sql_error::syntax)?;
    let mut types = Vec::new();
    if !params.trim().is_empty() {
        for name in params.split(',') {
            types.push(type_input(catalog, name.trim())?);
        }
    }
    function_lookup(catalog.procedure_by_signature(schema.as_deref(), &function, &types), raw)?
        .ok_or_else(|| Diagnostic::error(
            SqlState::UNDEFINED_FUNCTION, format!("function \"{raw}\" does not exist"),
        ).into())
}

pub fn regtype_input(catalog: &dyn Builtins, raw: &str) -> error::Result<Oid> {
    match raw.trim() {
        "-" => Ok(Oid::INVALID),
        value => value.parse::<u32>().map(Oid).or_else(|_| type_input(catalog, value)),
    }
}

pub fn type_input(catalog: &dyn Builtins, raw: &str) -> error::Result<Oid> {
    // All dimensions of an array share the element's one pg_type row.
    let mut base = raw.trim();
    let mut array = false;
    while let Some(element) = base.strip_suffix("[]") {
        array = true;
        base = element.trim_end();
    }
    let object;
    let (schema, canonical) = match base.to_ascii_lowercase().as_str() {
        "any" => return Err(sql_error::syntax()),
        "int" | "integer" => (Some("pg_catalog"), "int4"),
        "smallint" => (Some("pg_catalog"), "int2"),
        "bigint" => (Some("pg_catalog"), "int8"),
        "decimal" => (Some("pg_catalog"), "numeric"),
        "boolean" => (Some("pg_catalog"), "bool"),
        "double precision" => (Some("pg_catalog"), "float8"),
        "real" => (Some("pg_catalog"), "float4"),
        "character varying" => (Some("pg_catalog"), "varchar"),
        "char" | "character" => (Some("pg_catalog"), "bpchar"),
        "time without time zone" => (Some("pg_catalog"), "time"),
        "time with time zone" => (Some("pg_catalog"), "timetz"),
        "timestamp without time zone" => (Some("pg_catalog"), "timestamp"),
        "timestamp with time zone" => (Some("pg_catalog"), "timestamptz"),
        _ => {
            object = parser::postgres_object_name(base).ok_or_else(sql_error::syntax)?;
            (object.0.as_deref(), object.1.as_str())
        }
    };
    let element = catalog.type_oid(schema, canonical).map_err(|err| {
        if let Some(ns) = schema.filter(|_| matches!(err.downcast_ref::<::catalog::Error>(), Some(::catalog::Error::SchemaNotFound))) {
            return Diagnostic::error(SqlState::INVALID_SCHEMA_NAME, format!(r#"schema "{ns}" does not exist"#)).into();
        }
        err
    })?;
    let oid = match element {
        Some(oid) if array => catalog.array_type_oid(oid)?,
        other => other,
    }.ok_or_else(|| {
        Diagnostic::error(
            SqlState::UNDEFINED_OBJECT,
            format!("type \"{raw}\" does not exist"),
        )
    })?;
    Ok(oid)
}

fn signature(raw: &str) -> error::Result<(&str, &str)> {
    let (name, args) = raw.trim().split_once('(').ok_or_else(||
        Diagnostic::error(SqlState::INVALID_TEXT_REPRESENTATION, "expected a left parenthesis"))?;
    let args = args.strip_suffix(')').ok_or_else(||
        Diagnostic::error(SqlState::INVALID_TEXT_REPRESENTATION, "expected a right parenthesis"))?;
    Ok((name.trim(), args))
}

pub fn registered_object(resolver: ::catalog::Resolver<'_, '_>, ty: Oid, raw: &str) -> error::Result<Oid> {
    let raw = raw.trim();
    if let Ok(n) = raw.parse::<u32>() { return Ok(Oid(n)); }
    if matches!(ty, Oid::REGOPER | Oid::REGOPERATOR) {
        let (operator, types) = if ty == Oid::REGOPERATOR {
            let (name, args) = signature(raw)?;
            let binder = crate::state::Binder::simple(resolver);
            let operand = |s: &str| if s.trim().eq_ignore_ascii_case("none") {
                Ok(Oid::INVALID)
            } else {
                type_input(&binder, s)
            };
            let (a, b) = args.split_once(',').ok_or_else(|| Diagnostic::error(
                SqlState::INVALID_TEXT_REPRESENTATION, "expected two argument types"))?;
            (name, Some((operand(a)?, operand(b)?)))
        } else { (raw, None) };
        let (schema, symbol) = match operator.rsplit_once('.') {
            Some((ns, op)) => (Some(ns.trim_matches('"')), op),
            None => (None, operator),
        };
        let missing = || Diagnostic::error(SqlState::UNDEFINED_FUNCTION, format!("operator does not exist: {raw}"));
        if let Some(ns) = schema {
            if resolver.namespace_oid(ns)?.is_none() { return Err(missing().into()); }
        }
        if let Some((left, right)) = types {
            return resolver.operator_oid(schema, symbol, left, right)?.ok_or_else(|| missing().into());
        }
        return match resolver.operator_ids(schema, symbol)?.as_slice() {
            [id] => Ok(*id),
            [] => Err(missing().into()),
            _ => Err(Diagnostic::error(SqlState::AMBIGUOUS_FUNCTION,
                format!("more than one operator named {raw}")).into()),
        };
    }
    if raw == "-" { return Ok(Oid::INVALID); }
    let invalid = || Diagnostic::error(SqlState::INVALID_TEXT_REPRESENTATION, "invalid name syntax");
    // Registered names are input values. Only a leading quote starts
    // a delimited identifier. An embedded quote in a bare name is data.
    let (schema, name) = if !raw.is_empty() && !raw.starts_with('"')
        && !raw.contains('.') && !raw.contains(char::is_whitespace)
    {
        (None, raw.to_ascii_lowercase())
    } else {
        parser::postgres_object_name(raw).ok_or_else(invalid)?
    };
    if schema.is_some() && !matches!(ty, Oid::REGCOLLATION | Oid::REGDICTIONARY) {
        return Err(invalid().into());
    }
    let (kind, id, state) = match ty {
        Oid::REGROLE => ("role", resolver.role_oid(&name)?, SqlState::UNDEFINED_OBJECT),
        Oid::REGNAMESPACE => ("schema", resolver.namespace_oid(&name)?, SqlState::INVALID_SCHEMA_NAME),
        Oid::REGDATABASE => ("database", resolver.database_id_by_name(&name)?, SqlState::UNDEFINED_OBJECT),
        Oid::REGCOLLATION => {
            let id = match schema.as_deref() {
                Some(ns) if resolver.namespace_oid(ns)?.is_none() => None,
                ns => resolver.collation_oid(ns, &name)?,
            };
            ("collation", id, SqlState::UNDEFINED_OBJECT)
        }
        Oid::REGDICTIONARY => return resolver.support_oid(
            ::catalog::SupportKind::Dictionary,
            ::catalog::TableName { schema: schema.as_deref().unwrap_or_default(), table: &name },
        ).map_err(Into::into),
        _ => return Err(sql_error::unsupported()),
    };
    id.ok_or_else(|| Diagnostic::error(state, format!(r#"{kind} "{name}" does not exist"#)).into())
}
