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

pub(super) fn literal(
    catalog: &dyn Builtins,
    expr: &Expr,
    to: Oid,
) -> error::Result<Option<Oid>> {
    let Expr::Literal(literal) = expr else {
        return Ok(None);
    };
    if literal.form != LiteralForm::Text {
        return Ok(None);
    }
    let raw = std::str::from_utf8(&literal.bytes).map_err(|_| sql_error::invalid_row())?;
    let name = raw.trim().to_ascii_lowercase();
    if name == "-" {
        return Ok(Some(Oid::INVALID));
    }
    if name.parse::<i64>().is_ok() {
        return Ok(None);
    }
    if to == Oid::REGPROC {
        let (schema, unqualified) = parser::postgres_object_name(raw).ok_or_else(sql_error::syntax)?;
        if !catalog.builtin_namespace(schema.as_deref())? {
            return Err(Diagnostic::error(SqlState::UNDEFINED_FUNCTION,
                format!("function \"{raw}\" does not exist")).into());
        }
        return match catalog.procedure_oids(&unqualified)?.as_slice() {
            [oid] => Ok(Some(*oid)),
            [] => Err(Diagnostic::error(
                SqlState::UNDEFINED_FUNCTION,
                format!("function \"{raw}\" does not exist"),
            )
            .into()),
            _ => Err(Diagnostic::error(
                SqlState::AMBIGUOUS_FUNCTION,
                format!("function name \"{raw}\" is not unique"),
            )
            .into()),
        };
    }
    let object;
    let (schema, canonical) = match name.as_str() {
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
        "integer[]" => (Some("pg_catalog"), "_int4"),
        "text[]" => (Some("pg_catalog"), "_text"),
        "aclitem[]" => (Some("pg_catalog"), "_aclitem"),
        "time without time zone" => (Some("pg_catalog"), "time"),
        "time with time zone" => (Some("pg_catalog"), "timetz"),
        "timestamp without time zone" => (Some("pg_catalog"), "timestamp"),
        "timestamp with time zone" => (Some("pg_catalog"), "timestamptz"),
        _ => {
            object = parser::postgres_object_name(raw).ok_or_else(sql_error::syntax)?;
            (object.0.as_deref(), object.1.as_str())
        }
    };
    let oid = catalog.type_oid(schema, canonical)?.ok_or_else(|| {
        Diagnostic::error(
            SqlState::UNDEFINED_OBJECT,
            format!("type \"{raw}\" does not exist"),
        )
    })?;
    Ok(Some(oid))
}
