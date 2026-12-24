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

//! Resolve SQL type declarations, storage attributes and routine signatures.
use crate::table::columns;
use parser::{Node, NodeKind};

pub(crate) mod composite;
pub(crate) mod cast;
pub(crate) mod domain;
pub(crate) mod range;
pub(crate) mod type_drop;

pub(crate) fn column_collation(attributes: &[Node]) -> error::Result<Option<&Node>> {
    let mut clauses = attributes.iter().filter(|attr| attr.kind() == NodeKind::Collation);
    let first = clauses.next();
    if let Some(duplicate) = clauses.next() {
        return Err(sql_error::Diagnostic::error(
            sql_error::SqlState::SYNTAX_ERROR,
            "multiple COLLATE clauses not allowed",
        ).at_offset(duplicate.span().start).into());
    }
    Ok(first)
}

pub(crate) fn resolve_column_declaration(
    resolver: catalog::Resolver<'_, '_>,
    target: &Node,
    attributes: &[Node],
    def: &mut catalog_types::column_history::ColumnDefinition,
) -> error::Result<()> {
    resolve_column_type(resolver, target, def)?;
    for attr in attributes.iter().filter(|attr| attr.kind() == parser::NodeKind::PgStorage) {
        def.storage_strategy = column_storage(def, attr.as_text())?;
    }
    let mut compression = attributes.iter().filter(|attr| attr.kind() == parser::NodeKind::PgCompression);
    if let Some(attr) = compression.next() {
        if let Some(duplicate) = compression.next() {
            return Err(sql_error::Diagnostic::error(sql_error::SqlState::SYNTAX_ERROR,
                r#"syntax error at or near "compression""#).at_offset(duplicate.span().start).into());
        }
        def.compression = column_compression(def, attr.as_text())?;
    }
    let Some(clause) = column_collation(attributes)? else {
        return Ok(());
    };
    let ty = def.sql_type.as_mut().ok_or_else(sql_error::unsupported)?;
    resolve_collation(resolver, clause, ty)
}

pub(crate) fn column_compression(
    def: &catalog_types::column_history::ColumnDefinition,
    method: &[u8],
) -> error::Result<Option<catalog_types::column_history::CompressionMethod>> {
    use catalog_types::column_history::CompressionMethod;
    use sql_error::{Diagnostic, SqlState};
    let method = std::str::from_utf8(method)?;
    if let Some(ty) = def.sql_type.as_ref().and_then(|t| t.builtin()) {
        if ty.storage() == "p" {
            return Err(Diagnostic::error(SqlState::FEATURE_NOT_SUPPORTED,
                format!("column data type {} does not support compression", ty.display_name())).into());
        }
    }
    let value = match method {
        "default" => None,
        "pglz" => Some(CompressionMethod::Pglz),
        "lz4" => return Err(Diagnostic::error(SqlState::FEATURE_NOT_SUPPORTED,
            "compression method lz4 not supported").into()),
        _ => return Err(Diagnostic::error(SqlState::INVALID_PARAMETER_VALUE,
            format!(r#"invalid compression method "{method}""#)).into()),
    };
    Ok(value)
}

pub(crate) fn column_storage(
    def: &catalog_types::column_history::ColumnDefinition,
    strategy: &[u8],
) -> error::Result<Option<catalog_types::column_history::StorageStrategy>> {
    use catalog_types::column_history::StorageStrategy;
    use sql_error::{Diagnostic, SqlState};
    let strategy = std::str::from_utf8(strategy)?;
    let value = match strategy.to_ascii_lowercase().as_str() {
        "default" => None,
        "plain" => Some(StorageStrategy::Plain),
        "external" => Some(StorageStrategy::External),
        "extended" => Some(StorageStrategy::Extended),
        "main" => Some(StorageStrategy::Main),
        _ => return Err(Diagnostic::error(SqlState::INVALID_PARAMETER_VALUE,
            format!(r#"invalid storage type "{strategy}""#)).into()),
    };
    if let Some(ty) = def.sql_type.as_ref().and_then(|t| t.builtin()) {
        if ty.storage() == "p" && value.is_some_and(|v| v != StorageStrategy::Plain) {
            return Err(Diagnostic::error(SqlState::FEATURE_NOT_SUPPORTED,
                format!("column data type {} can only have storage PLAIN", ty.display_name())).into());
        }
    }
    Ok(value)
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
        ).at_offset(clause.span().start).into());
    }
    let label = std::str::from_utf8(clause.as_text()).map_err(|_| sql_error::syntax())?;
    let (schema, name) = label.split_once('.').map_or((None, label), |(ns, n)| (Some(ns), n));
    let oid = resolver.collation_oid(schema, name)?.ok_or_else(|| {
        sql_error::Diagnostic::error(
            sql_error::SqlState::UNDEFINED_OBJECT,
            format!(r#"collation "{label}" for encoding "UTF8" does not exist"#),
        ).at_offset(clause.span().start)
    })?;
    *ty = ty.with_collation_oid(oid).ok_or_else(sql_error::unsupported)?;
    Ok(())
}

pub(crate) fn storage_type(
    ty: sql_types::SqlType,
) -> error::Result<(catalog_types::column_history::ColumnKind, u32)> {
    catalog_types::column_history::ColumnKind::from_type(&ty).ok_or_else(sql_error::unsupported)
}

pub fn declared_type_oid(
    resolver: catalog::Resolver<'_, '_>,
    target: &Node,
) -> error::Result<Option<catalog::Oid>> {
    let mut base = target;
    while let Some(parser::CollectionChildren::Array(element)) = base.collection_children() {
        base = element;
    }
    let Some((schema, name)) = parser::expression::declared_type_name(base) else {
        if target.collection_children().is_some() {
            return Err(sql_error::unsupported());
        }
        return Ok(None);
    };
    let oid = resolver
        .type_oid(schema, name)?
        .ok_or_else(|| sql_error::Diagnostic::error(
            sql_error::SqlState::UNDEFINED_OBJECT,
            format!("type \"{name}\" does not exist"),
        ).at_offset(target.span().start))?;
    let oid = if target.collection_children().is_some() {
        resolver.array_type_oid(oid)?.ok_or_else(sql_error::unsupported)?
    } else {
        oid
    };
    Ok(Some(oid))
}

pub(crate) fn sequence_width(
    resolver: catalog::Resolver<'_, '_>, ty: &Node,
) -> error::Result<sql_types::IntegerWidth> {
    use sql_types::{IntegerWidth, postgres::Oid};
    match declared_type_oid(resolver, ty)? {
        Some(Oid::INT2) => Ok(IntegerWidth::I16),
        Some(Oid::INT4) => Ok(IntegerWidth::I32),
        Some(Oid::INT8) => Ok(IntegerWidth::I64),
        _ => Err(sql_error::Diagnostic::error(sql_error::SqlState::INVALID_PARAMETER_VALUE,
            "sequence type must be smallint, integer, or bigint").into()),
    }
}

// Object identity lookup reports a missing type without the declaration's source position.
pub(crate) fn identity_type(resolver: catalog::Resolver<'_, '_>, node: &parser::Node) -> error::Result<sql_types::SqlType> {
    resolve_signature_type(resolver, node, true).map_err(|err| match err.downcast::<sql_error::LocatedDiagnostic>() {
        Ok(located) if located.diagnostic.state == sql_error::SqlState::UNDEFINED_OBJECT => located.diagnostic.into(),
        Ok(located) => located.into(),
        Err(err) => err,
    })
}

pub fn signature_type(resolver: catalog::Resolver<'_, '_>, node: &parser::Node) -> error::Result<sql_types::SqlType> {
    resolve_signature_type(resolver, node, false)
}

fn resolve_signature_type(
    resolver: catalog::Resolver<'_, '_>, node: &parser::Node, aggregate_identity: bool,
) -> error::Result<sql_types::SqlType> {
    if node.kind() == parser::NodeKind::Missing { return Err(sql_error::syntax()); }
    let declared = declared_type_oid(resolver, node)?;
    if aggregate_identity && declared == Some(catalog::Oid::ANY) {
        return Ok(catalog::Oid::ANY.sql_type());
    }
    if let Some(oid @ (catalog::Oid::ANYELEMENT | catalog::Oid::ANYARRAY | catalog::Oid::ANYENUM | catalog::Oid::ANYCOMPATIBLE | catalog::Oid::ANYCOMPATIBLEARRAY)) = declared {
        return Ok(oid.sql_type());
    }
    let ty = declaration_type(resolver, node, b"arg")?;
    if ty.is_domain() || ty.is_named_enum() { return Ok(ty); }
    if let Some(t) = ty.builtin() {
        if ty.is_domain() && resolver.type_definition(ty.oid())?.is_some_and(|row| row.is_base_definition()) { return Ok(ty); }
        if t.pseudo() || t != ty.oid() { return Err(sql_error::unsupported()); }
        return Ok(t.sql_type());
    }
    if ty.enum_members().is_none() && !ty.is_domain() && ty.record_element().is_none()
        && ty.enum_element().is_none() {
        resolver.composite_fields(ty.oid())?;
    }
    Ok(ty)
}

/// Resolve a routine parameter or return declaration, including its typmod.
pub fn declaration_type(
    resolver: catalog::Resolver<'_, '_>,
    node: &Node,
    name: &[u8],
) -> error::Result<sql_types::SqlType> {
    let mut column = columns::bind_column_type(1, name, node, true, true).map_err(column_error)?;
    resolve_column_type(resolver, node, &mut column)?;
    column.sql_type.ok_or_else(sql_error::unsupported)
}

pub(crate) fn resolve_column_type(
    resolver: catalog::Resolver<'_, '_>,
    target: &Node,
    def: &mut catalog_types::column_history::ColumnDefinition,
) -> error::Result<()> {
    let Some(oid) = declared_type_oid(resolver, target)? else { return Ok(()) };
    if def.storage.virtual_only {
        resolver.check_virtual_type(oid, &def.name)?;
    }
    use catalog_types::column_history::ColumnKind;
    if let Some(ty) = sql_types::postgres::Oid::as_builtin(oid) {
        if !ty.pseudo() && !ty.supports_value() { return Err(sql_error::unsupported()); }
        if ty.pseudo() {
            return Err(sql_error::Diagnostic::error(
                sql_error::SqlState::INVALID_TABLE_DEFINITION,
                format!(
                    "column \"{}\" has pseudo-type {}",
                    String::from_utf8_lossy(&def.name),
                    ty.name()
                ),
            )
            .into());
        }
        if ty == sql_types::Oid::TIMESTAMPTZ && def.data_type == ColumnKind::PgTimestamp {
            def.change_type(ColumnKind::PgTimestampTz, def.size);
        } else if matches!(ty, sql_types::Oid::TEXT | sql_types::Oid::BYTEA) {
            let (kind, width) = storage_type(ty.sql_type())?;
            def.change_type(kind, width);
        } else if def.data_type == ColumnKind::Composite {
            let (kind, width) = ColumnKind::catalog_scalar(ty).ok_or_else(sql_error::unsupported)?;
            def.change_type(kind, width);
            if matches!(ty, sql_types::Oid::VARCHAR_ARRAY | sql_types::Oid::BPCHAR_ARRAY | sql_types::Oid::NUMERIC_ARRAY) {
                let mut element = target;
                while let Some(parser::CollectionChildren::Array(child)) = element.collection_children() {
                    element = child;
                }
                let syntax = parser::expression::type_syntax(element);
                if ty == sql_types::Oid::NUMERIC_ARRAY {
                    if syntax.has_precision {
                        let precision = u16::try_from(syntax.precision).map_err(|_| sql_error::unsupported())?;
                        let scale = if syntax.has_scale { syntax.scale as i64 } else { 0 };
                        let scale = i16::try_from(scale).map_err(|_| sql_error::unsupported())?;
                        let element = sql_types::SqlType::numeric(precision, scale).ok_or_else(sql_error::unsupported)?;
                        def.sql_type = Some(sql_types::SqlType::from_catalog(
                            ty, element.typmod(), ty.default_collation(),
                        ).ok_or_else(sql_error::unsupported)?);
                    }
                    return Ok(());
                }
                let length = match syntax.argument_count {
                    0 if ty == sql_types::Oid::BPCHAR_ARRAY && parser::expression::explicit_type_name(element).is_none() => Some(1),
                    0 => None,
                    1 => Some(u32::try_from(syntax.length).map_err(|_| sql_error::unsupported())?),
                    _ => return Err(sql_error::unsupported()),
                };
                if let Some(length) = length {
                    def.sql_type = Some(ty.declared(length).ok_or_else(sql_error::unsupported)?);
                }
            }
        }
    } else if let Some(domain) = resolver.domain_type(oid)? {
        let (kind, size) = storage_type(domain.clone())?;
        def.change_type(kind, size);
        def.sql_type = Some(domain);
    } else {
        let row = resolver.type_definition(oid)?.ok_or(catalog::Error::InvalidCatalog)?;
        if let Some(ty) = resolver.range_type(oid)? {
            let (kind, size) = storage_type(ty.clone())?;
            def.change_type(kind, size);
            def.sql_type = Some(ty);
            return Ok(());
        }
        if matches!(row.typtype.as_str(), "r" | "m") {
            return Err(sql_error::unsupported());
        }
        if row.typtype == "e" {
            def.change_type(ColumnKind::NamedEnum, 4);
        } else {
            let ty = resolver.resolve_type(oid, -1, catalog::Oid::INVALID)?;
            if !ty.is_composite() && ty.record_element().is_none() {
                return Err(sql_error::unsupported());
            }
            def.change_type(ColumnKind::Composite, u16::MAX.into());
            def.sql_type = Some(ty);
            return Ok(());
        }
        def.sql_type = Some(resolver.resolve_type(oid, -1, catalog::Oid::INVALID)?);
    }
    Ok(())
}

pub(crate) fn check_column_name(name: &[u8]) -> error::Result<()> {
    if catalog::is_system_column(name) {
        return Err(sql_error::Diagnostic::error(
            sql_error::SqlState::DUPLICATE_COLUMN,
            format!(
                "column name \"{}\" conflicts with a system column name",
                String::from_utf8_lossy(name)
            ),
        )
        .into());
    }
    Ok(())
}

pub(crate) fn column_error(error: columns::ColumnError) -> error::Error {
    use columns::ColumnError;
    use catalog_types::integer_defaults::DecodeError;
    match error {
        ColumnError::IdentityType => sql_error::Diagnostic::error(
            sql_error::SqlState::INVALID_PARAMETER_VALUE,
            "identity column type must be smallint, integer, or bigint",
        ).into(),
        ColumnError::IdentityOptions(e) => sql_error::Diagnostic::error(
            sql_error::SqlState::INVALID_PARAMETER_VALUE,
            e.to_string(),
        ).into(),
        ColumnError::Unsupported => sql_error::unsupported(),
        ColumnError::UnknownColumn => sql_error::unknown_column(),
        ColumnError::DuplicateColumn(name) => sql_error::Diagnostic::error(
            sql_error::SqlState::DUPLICATE_COLUMN,
            format!(r#"column "{}" specified more than once"#, String::from_utf8_lossy(&name)),
        ).into(),
        ColumnError::MultiplePrimaryKeys => sql_error::invalid_definition(),
        ColumnError::ConflictingAttributes => sql_error::syntax(),
        ColumnError::NotNullNames(first, second) => sql_error::Diagnostic::error(
            sql_error::SqlState::SYNTAX_ERROR,
            format!(r#"conflicting not-null constraint names "{first}" and "{second}""#),
        ).into(),
        ColumnError::NotNullInheritance { column, inline } => {
            let what = if inline { "declarations for not-null constraints" } else { "declaration for not-null constraint" };
            sql_error::Diagnostic::error(sql_error::SqlState::SYNTAX_ERROR,
                format!(r#"conflicting NO INHERIT {what} on column "{}""#, String::from_utf8_lossy(&column))).into()
        }
        ColumnError::InvalidBoolean => sql_error::Diagnostic::error(sql_error::SqlState::INVALID_TEXT_REPRESENTATION, "invalid input syntax for type").into(),
        ColumnError::TypeMismatch => sql_error::Diagnostic::error(
            sql_error::SqlState::DATATYPE_MISMATCH,
            "default expression has incompatible type",
        )
        .into(),
        ColumnError::IntegerDefault(DecodeError::Invalid) => {
            sql_error::Diagnostic::error(sql_error::SqlState::INVALID_TEXT_REPRESENTATION, "invalid input syntax for integer").into()
        }
        ColumnError::IntegerDefault(DecodeError::OutOfRange) => {
            sql_error::Diagnostic::error(sql_error::SqlState::NUMERIC_VALUE_OUT_OF_RANGE, "numeric value out of range").into()
        }
    }
}


pub(crate) fn type_source<'a>(
    resolver: catalog::Resolver<'_, 'a>,
    ty: parser::TableReference<'a>,
) -> error::Result<catalog::TableName<'a>> {
    use sql_error::{Diagnostic, SqlState};
    let name = crate::command::table_name(ty)?;
    if let Some(relation) = resolver.relation(name)?.filter(|r| r.is_composite()) {
        return Ok(relation.name());
    }
    let schema = (!name.schema.is_empty()).then_some(name.schema);
    if resolver.type_oid(schema, name.table)?.is_none() {
        return Err(Diagnostic::error(
            SqlState::UNDEFINED_OBJECT,
            format!(r#"type "{}" does not exist"#, name.table),
        )
        .into());
    }
    Err(Diagnostic::error(SqlState::WRONG_OBJECT_TYPE, format!("type {} is not a composite type", name.table))
        .into())
}
