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

//! Table declarations, inheritance, constraint binding and physical layout changes.
pub(crate) mod alter;
pub(crate) mod alter_table;
pub(crate) mod checks;
pub(crate) mod create;
pub(crate) mod definition;
pub(crate) mod foreign_key;
pub(crate) mod inheritance;
pub(crate) mod maintenance;
pub(crate) mod options;
pub(crate) mod truncate;
pub(crate) mod constraint;
pub(crate) mod relation;
pub(crate) mod layout;
pub(crate) mod batch;
pub(crate) mod defaults;
pub(crate) mod columns;
mod like;
mod references;

use crate::host::Execution;
use crate::notices::relation_exists;
use crate::table::create::CreateTable;
use crate::Ddl;
use crate::notices::Notices;
use catalog_types::native_table::VersionedColumns;
use row_store::RowCodec;

pub(crate) fn create_table<'sql>(
    runtime: &impl Execution,
    ddl: &Ddl<'_, impl catalog_storage::SchemaChange>,
    table: CreateTable<'sql>,
    notices: &mut Notices,
    references: Option<&mut Vec<crate::table::definition::ForeignKey<'sql>>>,
) -> error::Result<Option<catalog::Oid>> {
    let snapshot = ddl.storage.view()?;
    let resolver = ddl.catalog.resolver(snapshot.as_ref()).with_search_path(ddl.path);
    let name = resolver.creation_target(binding::declaration::table_name(table.target)?)?;
    // Only the creation namespace matters. Concurrent creators arbitrate
    // through unique catalog keys.
    if table.if_not_exists && resolver.relation(name)?.is_some() {
        return relation_exists(name.table, true, notices).map(|_| None);
    }
    let (mut parents, mut copies) = inheritance::expand(ddl, resolver, &table, notices)?;
    let mut columns = crate::table::definition::TableElements::bind_expanded(
        table.target.name,
        table.elements,
        std::mem::take(&mut parents.columns),
        copies.iter_mut().map(|c| std::mem::take(&mut c.columns)),
    )?;
    let mut merged = Vec::new();
    for check in &columns.checks {
        if let Some(raw) = check.name {
            let key = std::str::from_utf8(raw)?;
            if let Some(inherited) = parents.copies.iter().flat_map(|c| &c.checks).find(|c| c.name == key) {
                if check.no_inherit || (inherited.enforced && !check.enforced) {
                    return Err(catalog::Error::CheckConflict {
                        name: key.to_owned(),
                        kind: if check.no_inherit { "inherited" } else { "NOT ENFORCED" },
                        table: name.table.into(),
                    }
                    .into());
                }
            }
            if parents.merge_local_check(key) {
                merged.push(key.to_owned());
            }
        }
    }
    for copy in &mut copies {
        if table.partition.is_none() {
            if let Some(key) = copy.primary.take() {
                if columns.indexes.iter().any(|i| i.primary) || columns.columns.iter().any(|c| c.key_position != 0)
                {
                    return Err(sql_error::Diagnostic::error(
                        sql_error::SqlState::INVALID_TABLE_DEFINITION,
                        format!(r#"multiple primary keys for table "{}" are not allowed"#, name.table),
                    )
                    .into());
                }
                columns.indexes.push(key);
            }
        }
        for check in &copy.checks {
            if parents.merge_local_check(&check.name) {
                merged.push(check.name.clone());
            }
        }
        for mut copied in copy.not_null.drain(..) {
            if let Some(local) = columns.not_null.iter_mut().find(|n| n.column == copied.column) {
                crate::table::definition::merge_not_null_name(
                    &mut copied,
                    std::mem::take(&mut local.constraint),
                )?;
                *local = copied;
            } else {
                columns.not_null.push(copied);
            }
        }
    }
    // A local primary key also owns its NOT NULL requirements, even
    // when those columns are already required by an inherited key.
    for column in columns
        .columns
        .iter()
        .filter(|c| c.key_position != 0)
        .map(|c| &c.name)
        .chain(columns.indexes.iter().filter(|i| i.primary).flat_map(|i| &i.columns))
    {
        if !columns.not_null.iter().any(|n| &n.column == column) {
            columns.not_null.push(catalog_types::change::NotNullName {
                column: column.clone(),
                constraint: String::new(),
                no_inherit: false,
                validated: true,
            });
        }
    }
    parents.merge_requirements(&mut columns.not_null);
    for col in &columns.columns {
        crate::types::check_column_name(&col.name)?;
        if col.key_position != 0 && col.storage.virtual_only {
            return Err(catalog::Error::VirtualPrimary.into());
        }
    }
    resolve_types(runtime, table.elements, resolver, &mut columns, name.schema)?;
    // A partitioned parent owns a logical index tree. Each child resolves
    // its physical key when the leaf schema is created.
    if let Some(key) = columns.columns.iter_mut().find(|c| table.partition.is_some() && c.key_position != 0) {
        key.key_position = 0;
        columns.indexes.push(crate::table::definition::primary(
            table.target.name,
            vec![key.name.clone()],
            Vec::new(),
            columns.primary_name.take().as_deref().map(str::as_bytes),
        )?);
    }
    if columns.columns.iter().all(|c| c.key_position == 0) {
        columns.columns.insert(0, catalog_types::native_table::row_id());
    }
    let mut schema = VersionedColumns::initial(columns.columns);
    let mut primary_include = Vec::new();
    if table.partition.is_none() {
        if let Some(key) = catalog::take_clustered_primary(&mut schema, &mut columns.indexes)? {
            if !key.generated {
                columns.primary_name = Some(String::from_utf8(key.name).map_err(|_| sql_error::unsupported())?);
            }
            primary_include = key.include;
        }
    }
    RowCodec::validate_columns(&schema)?;
    let partition = crate::partition::prepare_key(runtime, name, table.unlogged, table.partition)?;
    let create = || {
        let mut owners = Vec::new();
        if !columns.serials.is_empty() {
            let attributes = schema.columns.iter_mut().filter(|c| c.definition.visible);
            for (slot, attribute) in attributes.enumerate() {
                if columns.serials.binary_search(&slot).is_ok() {
                    let sequence = ddl.create_serial_sequence(name, &attribute.definition, table.unlogged)?;
                    defaults::serial(runtime, &mut attribute.definition, sequence, None)?;
                    owners.push((sequence, (slot + 1) as i64));
                }
            }
        }
        let definition = catalog::TableDefinition {
            options: &table.storage,
            unlogged: table.unlogged,
            schema: &schema,
            primary_name: columns.primary_name.as_deref(),
            primary_include: &primary_include,
            indexes: &columns.indexes,
            not_null: &columns.not_null,
        };
        let mut expressions = crate::table::checks::table_expressions(runtime, name, resolver, columns.generated, columns.checks)?;
        for copy in parents.copies.iter().chain(&copies) {
            ddl.copy_expressions(copy, &mut expressions);
        }
        let oid = ddl.define_table(crate::CreateTable {
            name, definition, partition, expressions, identity_names: columns.identity_names,
        })?;
        for copy in &copies {
            ddl.finish_copy(name, copy).map_err(|err| {
                if matches!(err.downcast_ref(), Some(catalog::Error::MultiplePrimaryKeys)) {
                    return sql_error::Diagnostic::error(
                        sql_error::SqlState::INVALID_TABLE_DEFINITION,
                        format!(r#"multiple primary keys for table "{}" are not allowed"#, name.table),
                    )
                    .into();
                }
                err
            })?;
        }
        if !parents.copies.is_empty() {
            ddl.link_parents(name, &parents)?;
        }
        ddl.own_sequences(name, &owners)?;
        for node in columns.exclusions {
            let mut index = crate::table::definition::exclusion(table.target.name, node)?
                .ok_or_else(sql_error::unsupported)?;
            index.target.schema = Some(name.schema.as_bytes());
            crate::index::create(ddl, runtime, index, notices)?;
        }
        if let Some(references) = references {
            references.extend(columns.foreign_keys);
        } else {
            ddl.add_foreign_keys(name, columns.foreign_keys)?;
        }
        Ok(oid)
    };
    match ddl.storage.with_savepoint(create) {
        Err(e) if matches!(e.downcast_ref(), Some(catalog::Error::TableExists)) => {
            relation_exists(name.table, table.if_not_exists, notices).map(|_| None)
        }
        Ok(oid) => {
            crate::notices::merged_constraints(notices, merged);
            Ok(Some(oid))
        }
        Err(error) => Err(error),
    }
}

pub(crate) fn resolve_types(
    runtime: &impl Execution,
    elements: &[parser::Node],
    resolver: catalog::Resolver<'_, '_>,
    bound: &mut crate::table::definition::TableElements<'_>,
    schema: &str,
) -> error::Result<()> {
    for column in elements.iter().filter_map(parser::Node::as_column_definition) {
        let [name] = parser::name_parts(column.name) else { return Err(sql_error::syntax()) };
        let def = bound.columns.iter_mut().find(|c| c.name == name.as_text()).ok_or(catalog::Error::MissingColumn)?;
        crate::types::resolve_column_declaration(resolver, column.data_type, column.attributes, def)?;
        if let Some(node) = column.attributes.iter().find(|n| n.kind() == parser::NodeKind::ColumnDefault) {
            let value = defaults::current(runtime, resolver, schema, def, Some(node))?;
            def.storage.replace_default_expression(value);
        }
    }
    bound.validate_index_types()
}
