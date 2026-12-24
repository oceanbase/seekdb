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

//! Query-backed relations. SQL provides the query tree, output types and row execution.
use super::{Ddl, Notices, TableReference, table_name};
use catalog_types::{
    change::FIRST_USER_COLUMN_ID,
    column_history::{ColumnDefinition, ColumnKind},
    native_table::{row_id, VersionedColumns},
};
use std::collections::BTreeSet;

pub(super) fn view<'sql, Q>(
    runtime: &impl super::execute::Queries<'sql, Q>,
    ddl: &Ddl<'_, impl catalog_storage::SchemaChange>,
    target: TableReference<'_>,
    columns: &[parser::Node],
    query: Q,
    replace: bool,
    options: &[catalog::RelationOption<'_>],
    notices: &mut Notices,
) -> error::Result<()> {
    let snapshot = ddl.storage.view()?;
    let resolver = ddl.catalog.resolver(snapshot.as_ref()).with_search_path(ddl.path);
    let mut name = resolver.creation_target(table_name(target)?)?;
    let mut tree = runtime.analyze_view(resolver, query)?;
    if let Some((schema, kind, relation)) = resolver.temporary_view_dependency(name.schema, &tree)? {
        notices.detail(
            format!(r#"view "{}" will be a temporary view"#, name.table),
            format!("It depends on temporary {kind} {relation}."),
        );
        if target.schema.is_some() {
            return Err(sql_error::Diagnostic::error(sql_error::SqlState::INVALID_TABLE_DEFINITION,
                "cannot create temporary relation in non-temporary schema").into());
        }
        name.schema = schema;
    }
    if columns.len() > tree.projection.len() {
        return Err(sql_error::Diagnostic::error(
            sql_error::SqlState::SYNTAX_ERROR,
            "CREATE VIEW specifies more column names than columns",
        )
        .into());
    }
    // Explicit column names replace a prefix of the SELECT target list.
    for (target, alias) in tree.projection.iter_mut().zip(columns) {
        target.display_name = alias.as_text().to_vec().into();
        target.explicit_alias = true;
    }
    let mut names = BTreeSet::new();
    for target in &tree.projection {
        if !names.insert(target.display_name.as_ref()) {
            return Err(sql_error::Diagnostic::error(
                sql_error::SqlState::DUPLICATE_COLUMN,
                format!(
                    "column \"{}\" specified more than once",
                    String::from_utf8_lossy(&target.display_name)
                ),
            )
            .into());
        }
    }
    ddl.create_view(name, tree, replace, options)
}

pub fn layout<'a>(
    resolver: catalog::Resolver<'_, '_>,
    aliases: &[parser::Node],
    outputs: impl ExactSizeIterator<Item = (&'a [u8], &'a sql_types::SqlType)>,
) -> error::Result<VersionedColumns> {
    if aliases.len() > outputs.len() {
        return Err(sql_error::Diagnostic::error(sql_error::SqlState::SYNTAX_ERROR,
            "too many column names were specified").into());
    }
    let mut columns = vec![row_id()];
    let mut seen = BTreeSet::new();
    for (slot, (name, ty)) in outputs.enumerate() {
        let name = aliases
            .get(slot)
            .map_or(name, parser::Node::as_text);
        crate::command::check_column_name(name)?;
        if !seen.insert(name) {
            return Err(sql_error::Diagnostic::error(sql_error::SqlState::DUPLICATE_COLUMN, "column already exists").into());
        }
        let ty = ty.clone();
        let (kind, size) = if ty.builtin().is_some() || ty.is_named_enum() || ty.is_domain() {
            crate::command::storage_type(ty.clone())?
        } else {
            resolver.composite_fields(ty.oid())?;
            (ColumnKind::Composite, u16::MAX.into())
        };
        let mut definition = ColumnDefinition::for_create(
            FIRST_USER_COLUMN_ID + slot as i64,
            name.to_vec(),
            kind,
            size,
            0,
            true,
        );
        if kind == ColumnKind::Composite || ty.is_named_enum() || ty.is_domain() {
            definition.sql_type = Some(ty);
        }
        columns.push(definition);
    }
    row_store::RowCodec::validate_layout(&columns)?;
    Ok(VersionedColumns::initial(columns))
}

pub fn create<T>(
    ddl: &Ddl<'_, impl catalog_storage::SchemaChange>,
    name: catalog::TableName<'_>,
    schema: &VersionedColumns,
    options: &[catalog::RelationOption<'_>],
    unlogged: bool,
    definition: Option<query::Query<'_>>,
    data: bool,
    if_not_exists: bool,
    notices: &mut Notices,
    populate: impl FnOnce() -> error::Result<T>,
) -> error::Result<Option<T>> {
    let result = ddl.storage.with_savepoint(|| {
        ddl.create_table(name, catalog::TableDefinition { unlogged, options, ..schema.into() })?;
        if let Some(definition) = definition {
            ddl.materialize_view(name, definition, data)?;
        }
        populate()
    });
    match result {
        Err(e) if matches!(e.downcast_ref(), Some(catalog::Error::TableExists)) => {
            super::relation_exists(name.table, if_not_exists, notices)?;
            Ok(None)
        }
        other => other.map(Some),
    }
}
