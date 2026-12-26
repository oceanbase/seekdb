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

//! Names and type properties shared by declarations and conflict inference.
mod datatype;
pub(crate) mod input;
mod routine;
pub use datatype::{
    declaration_type, declared_type_oid, identity_type, resolve_named_type, signature_type,
    DeclaredType,
};
pub use routine::RoutineSignature;

use ::catalog::{Resolver, TableName};
use parser::{Node, TableNameSyntax, TableReference};
use sql_error::{Diagnostic, SqlState};

pub fn table_name<'a>(source: TableReference<'a>) -> error::Result<catalog::TableName<'a>> {
    let table = std::str::from_utf8(source.name).map_err(|_| sql_error::syntax())?;
    let schema = match source.schema {
        Some(name) => std::str::from_utf8(name).map_err(|_| sql_error::syntax())?,
        None => "",
    };
    Ok(catalog::TableName { schema, table })
}

pub fn object_name<'a>(syntax: &TableNameSyntax<'a>) -> error::Result<TableName<'a>> {
    table_name(parser::TableReference {
        name: syntax.table.as_text(),
        schema: syntax.schema.map(parser::Node::as_text),
    })
}

pub fn resolve_operator_class(
    resolver: Resolver<'_, '_>,
    access: catalog::IndexMethod,
    ty: sql_types::postgres::Oid,
    name: Option<TableName<'_>>,
) -> error::Result<catalog::Oid> {
    let method = access.name();
    match (resolver.operator_class(access, ty, name)?, name) {
        (Some((oid, true)), _) => Ok(oid),
        (Some((_, false)), Some(class)) => Err(Diagnostic::error(
            SqlState::DATATYPE_MISMATCH,
            format!(
                r#"operator class "{}" does not accept data type {}"#,
                class.table,
                resolver.format_type(ty, None)?
            ),
        )
        .into()),
        (None, Some(class)) => Err(Diagnostic::error(
            SqlState::UNDEFINED_OBJECT,
            format!(
                r#"operator class "{}" does not exist for access method "{method}""#,
                class.table
            ),
        )
        .into()),
        _ => {
            let mut diagnostic = Diagnostic::error(
                SqlState::UNDEFINED_OBJECT,
                format!(
                    r#"data type {} has no default operator class for access method "{method}""#,
                    resolver.format_type(ty, None)?
                ),
            );
            diagnostic.hint = Some(format!("You must specify a {method} operator class or define a default {method} operator class for the data type."));
            Err(diagnostic.into())
        }
    }
}

pub fn resolve_collation(
    resolver: catalog::Resolver<'_, '_>,
    clause: &Node,
    ty: &mut sql_types::SqlType,
) -> error::Result<()> {
    if ty.collation_oid() == catalog::Oid::INVALID {
        let name = ty.builtin().map_or("this type", |t| t.display_name());
        return Err(sql_error::Diagnostic::error(
            sql_error::SqlState::DATATYPE_MISMATCH,
            format!("collations are not supported by type {name}"),
        )
        .at_offset(clause.span().start)
        .into());
    }
    let label = std::str::from_utf8(clause.as_text()).map_err(|_| sql_error::syntax())?;
    let (schema, name) = label
        .split_once('.')
        .map_or((None, label), |(ns, n)| (Some(ns), n));
    let oid = resolver.collation_oid(schema, name)?.ok_or_else(|| {
        sql_error::Diagnostic::error(
            sql_error::SqlState::UNDEFINED_OBJECT,
            format!(r#"collation "{label}" for encoding "UTF8" does not exist"#),
        )
        .at_offset(clause.span().start)
    })?;
    *ty = ty
        .with_collation_oid(oid)
        .ok_or_else(sql_error::unsupported)?;
    Ok(())
}
