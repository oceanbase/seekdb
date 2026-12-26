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

//! PostgreSQL cast targets, function result columns and textual input types.
//! Resolve the catalog identity before deciding whether a declaration needs
//! built-in typmods or input handling specific to a user-defined type.

use crate::catalog::Builtins;
use parser::Node;
use sql_error::{Diagnostic, SqlState};
use sql_types::{Oid, SqlType};

fn cast_type_oid(catalog: &dyn Builtins, schema: Option<&str>, name: &str) -> error::Result<Oid> {
    let canonical = match name {
        "char" if schema.is_none() => "bpchar",
        "\"char\"" => "char",
        _ => name,
    };
    catalog.type_oid(schema, canonical)?.ok_or_else(|| {
        Diagnostic::error(
            SqlState::UNDEFINED_OBJECT,
            format!("type \"{name}\" does not exist"),
        )
        .into()
    })
}

fn invalid_modifier() -> error::Error {
    Diagnostic::error(SqlState::INVALID_PARAMETER_VALUE, "invalid type modifier").into()
}

fn modifiers(nodes: &[Node], malformed: fn() -> error::Error) -> error::Result<Vec<i32>> {
    nodes
        .iter()
        .map(|node| std::str::from_utf8(node.as_text()).ok()?.parse().ok())
        .collect::<Option<_>>()
        .ok_or_else(malformed)
}

/// A named cast can supply the element type before its operand is bound.
/// Leave modifier decoding until after the pseudo-type and domain checks.
pub(crate) struct CastTarget<'a> {
    pub(crate) oid: Oid,
    name: &'a str,
    modifiers: &'a [Node],
}

impl<'a> CastTarget<'a> {
    pub(crate) fn resolve(
        catalog: &dyn Builtins,
        schema: Option<&str>,
        name: &'a str,
        modifiers: &'a [Node],
    ) -> error::Result<Self> {
        Ok(Self {
            oid: cast_type_oid(catalog, schema, name)?,
            name,
            modifiers,
        })
    }

    pub(crate) fn unmodified(&self) -> bool {
        self.modifiers.is_empty()
    }

    pub(crate) fn builtin(&self, type_offset: Option<usize>) -> error::Result<SqlType> {
        let sizes = modifiers(self.modifiers, invalid_modifier)?;
        builtin_declaration(self.oid, self.name, &sizes)
            .map_err(|err| crate::diagnostic::locate(err, type_offset))
    }

    pub(crate) fn array_input(&self, catalog: &dyn Builtins) -> error::Result<Option<SqlType>> {
        // Vectors also supply an element type. The constructor enforces
        // their additional length and null constraints.
        if self.oid.array_element().is_some() {
            self.builtin(None).map(Some)
        } else if !self.oid.is_builtin() && self.unmodified() {
            catalog.named_array_type(self.oid)
        } else {
            Ok(None)
        }
    }
}

pub(crate) fn record_column(catalog: &dyn Builtins, column: &Node) -> error::Result<SqlType> {
    let (schema, name, sizes) = column
        .function_column_type()
        .ok_or_else(sql_error::syntax)?;
    let oid = cast_type_oid(catalog, schema, name)?;
    if oid.is_builtin() {
        builtin_declaration(oid, name, &modifiers(sizes, sql_error::syntax)?)
    } else if let Some(domain) = catalog.domain_type(oid)? {
        Ok(domain)
    } else if let Some(array) = catalog.named_array_type(oid)? {
        Ok(array)
    } else {
        catalog.composite_fields(oid)?;
        SqlType::composite(oid).ok_or_else(sql_error::unsupported)
    }
}

fn length_declaration(oid: Oid, label: &str, length: i32, max: i32) -> error::Result<SqlType> {
    if !(1..=max).contains(&length) {
        let limit = if length < 1 {
            "must be at least 1".to_owned()
        } else {
            format!("cannot exceed {max}")
        };
        return Err(Diagnostic::error(
            SqlState::INVALID_PARAMETER_VALUE,
            format!("length for type {label} {limit}"),
        )
        .into());
    }
    oid.declared(length as u32).ok_or_else(invalid_modifier)
}

fn builtin_declaration(builtin: Oid, name: &str, sizes: &[i32]) -> error::Result<SqlType> {
    match (builtin, sizes) {
        (Oid::INTERVAL, [n]) => builtin.declared(*n as u32),
        (Oid::TIME | Oid::TIME_WITH_TIME_ZONE | Oid::TIMESTAMP | Oid::TIMESTAMPTZ, [n])
            if (0..=6).contains(n) =>
        {
            SqlType::from_catalog(builtin, *n, builtin.default_collation())
        }
        (Oid::BIT, []) if name == "bit" => builtin.declared(1),
        (Oid::BPCHAR, []) if name == "char" => builtin.declared(1),
        (_, []) => Some(builtin.sql_type()),
        (Oid::BIT | Oid::VARBIT, [n]) => {
            return length_declaration(builtin, builtin.name(), *n, SqlType::MAX_BITS)
        }
        (Oid::BPCHAR | Oid::BPCHAR_ARRAY, [n]) => {
            return length_declaration(builtin, "char", *n, SqlType::MAX_CHARACTERS)
        }
        (Oid::VARCHAR | Oid::VARCHAR_ARRAY, [n]) => {
            return length_declaration(builtin, "varchar", *n, SqlType::MAX_CHARACTERS)
        }
        (Oid::NUMERIC | Oid::NUMERIC_ARRAY, [p] | [p, _]) => {
            let scale = sizes.get(1).copied().unwrap_or(0);
            if !(1..=1000).contains(p) {
                return Err(Diagnostic::error(
                    SqlState::INVALID_PARAMETER_VALUE,
                    format!("NUMERIC precision {p} must be between 1 and 1000"),
                )
                .into());
            }
            if !(-1000..=1000).contains(&scale) {
                return Err(Diagnostic::error(
                    SqlState::INVALID_PARAMETER_VALUE,
                    format!("NUMERIC scale {scale} must be between -1000 and 1000"),
                )
                .into());
            }
            SqlType::numeric(*p as u16, scale as i16).and_then(|number| {
                SqlType::from_catalog(builtin, number.typmod(), builtin.default_collation())
            })
        }
        (Oid::NUMERIC | Oid::NUMERIC_ARRAY, _) => {
            return Err(Diagnostic::error(
                SqlState::INVALID_PARAMETER_VALUE,
                "invalid NUMERIC type modifier",
            )
            .into())
        }
        _ => None,
    }
    .ok_or_else(invalid_modifier)
}

/// Resolve the target before evaluating the input function. An unknown
/// type or invalid modifier is a statement error, not a rejected value.
pub fn input_type(catalog: &dyn Builtins, raw: &str) -> error::Result<(Oid, i32)> {
    let spec = parser::postgres_type_name(raw).map_err(|span| {
        if raw.trim().is_empty() {
            return Diagnostic::error(
                SqlState::SYNTAX_ERROR,
                format!(r#"invalid type name "{raw}""#),
            );
        }
        let token = raw.get(span.start..span.end).unwrap_or_default();
        let message = if token.is_empty() {
            "syntax error at end of input".to_owned()
        } else {
            format!(r#"syntax error at or near "{token}""#)
        };
        let mut report = Diagnostic::error(SqlState::SYNTAX_ERROR, message);
        report.context = Some(format!(r#"invalid type name "{raw}""#));
        report.position = raw
            .get(..span.start)
            .map(|prefix| prefix.chars().count() + 1);
        report
    })?;
    let schema = spec.schema.as_deref();
    let oid = cast_type_oid(catalog, schema, &spec.name)?;
    // Only the SQL keyword BIT implies length one. A quoted or qualified
    // catalog name denotes the underlying type without a length modifier.
    let modifier = if oid == Oid::BIT
        && spec.modifiers.is_empty()
        && (schema.is_some() || raw.trim_start().starts_with('"'))
    {
        -1
    } else if let Some(builtin) = Oid::as_builtin(oid) {
        builtin_declaration(builtin, &spec.name, &spec.modifiers)?.typmod()
    } else if spec.modifiers.is_empty() {
        -1
    } else {
        return Err(invalid_modifier());
    };
    if !spec.array {
        return Ok((oid, modifier));
    }
    let array = catalog.array_type_oid(oid)?.ok_or_else(|| {
        Diagnostic::error(
            SqlState::UNDEFINED_OBJECT,
            format!(r#"type "{raw}" does not exist"#),
        )
    })?;
    Ok((array, modifier))
}
