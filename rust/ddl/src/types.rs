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

//! Apply type declarations, storage and compression attributes to table columns.
use crate::table::columns;
use parser::{Node, NodeKind};

mod base;
pub(crate) mod command;
mod composite;
pub(crate) mod cast;
pub(crate) mod domain;
mod range;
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
    binding::declaration::resolve_collation(resolver, clause, ty)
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

pub(crate) fn storage_type(
    ty: sql_types::SqlType,
) -> error::Result<(catalog_types::column_history::ColumnKind, u32)> {
    catalog_types::column_history::ColumnKind::from_type(&ty).ok_or_else(sql_error::unsupported)
}

pub(crate) fn resolve_column_type(
    resolver: catalog::Resolver<'_, '_>,
    target: &Node,
    def: &mut catalog_types::column_history::ColumnDefinition,
) -> error::Result<()> {
    let Some(oid) = binding::declaration::declared_type_oid(resolver, target)? else { return Ok(()) };
    if def.storage.virtual_only {
        resolver.check_virtual_type(oid, &def.name)?;
    }
    if let Some(ty) = binding::declaration::resolve_named_type(
        resolver, target, &def.name, oid, def.data_type, def.size,
    )? {
        def.data_type = ty.kind;
        def.size = ty.size;
        def.sql_type = ty.sql_type;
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
        ColumnError::IdentityOptions(error) => error,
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
    let name = binding::declaration::table_name(ty)?;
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
