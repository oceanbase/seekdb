// Copyright (c) 2025 OceanBase.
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

//! ALTER TYPE uses the same ordered column passes as ALTER TABLE. All edits
//! in one statement yield a single replacement descriptor for dependent rows.
mod storage;

use crate::host::Execution;
use crate::Ddl;
use crate::notices::Notices;
use crate::command::ColumnChange;
use parser::TableReference;
use crate::table::alter::AttributeAction;
use crate::table::batch::bind_type;
use sql_error::{Diagnostic, SqlState};

pub(super) fn create(
    runtime: &impl Execution,
    ddl: &Ddl<'_, impl catalog_storage::SchemaChange>,
    resolver: catalog::Resolver<'_, '_>,
    target: TableReference<'_>,
    elements: &[parser::Node],
) -> error::Result<()> {
    let name = resolver.creation_target(binding::declaration::table_name(target)?)?;
    let mut bound = crate::table::definition::TableElements::bind(target.name, elements)?;
    crate::table::resolve_types(runtime, elements, resolver, &mut bound, name.schema)?;
    if !bound.indexes.is_empty()
        || !bound.checks.is_empty()
        || bound.columns.iter().any(|c| c.key_position != 0 || !c.nullable || c.storage.has_current_default)
    {
        return Err(sql_error::unsupported());
    }
    ddl.create_composite(name, &catalog_types::native_table::VersionedColumns::initial(bound.columns))
}

pub(super) fn alter_composite(
    runtime: &impl Execution,
    ddl: &Ddl<'_, impl catalog_storage::SchemaChange>,
    resolver: catalog::Resolver<'_, '_>,
    target: TableReference<'_>,
    actions: Vec<AttributeAction<'_>>,
    notices: &mut Notices,
) -> error::Result<()> {
    let name = binding::declaration::table_name(target)?;
    let owner = resolver.relation(name)?.ok_or_else(|| {
        Diagnostic::error(SqlState::UNDEFINED_TABLE, format!(r#"relation "{}" does not exist"#, name.table))
    })?;
    let duplicate = |field: &str| {
        Diagnostic::error(
            SqlState::DUPLICATE_COLUMN,
            format!(r#"column "{field}" of relation "{}" already exists"#, name.table),
        )
    };
    let mut table_notices = Notices::default();
    let cascade = actions.iter().all(|a| a.behavior == crate::DropBehavior::Cascade);
    let dropped = ddl.alter_composite(
        owner.name(),
        cascade,
        ddl.path,
        |schema| {
            let mut changes = storage::CompositeChanges::default();
            for action in &actions {
                let live = |field: &[u8]| {
                    schema
                        .columns
                        .iter()
                        .position(|c| c.lifetime.contains(schema.generation) && c.definition.name == field)
                };
                let field = match action.change {
                    ColumnChange::Add { definition, name, .. } => {
                        if live(name).is_some() {
                            return Err(duplicate(std::str::from_utf8(name)?).into());
                        }
                        let column = new_attribute(resolver, definition)?;
                        crate::append_column(schema, column, schema.generation)?;
                        continue;
                    }
                    ColumnChange::Drop { name, .. }
                    | ColumnChange::Type { name, .. }
                    | ColumnChange::Rename(name, _) => name,
                    _ => return Err(sql_error::syntax()),
                };
                let Some(index) = live(field) else {
                    let text = std::str::from_utf8(field)?;
                    let msg = if matches!(action.change, ColumnChange::Rename(..)) {
                        format!(r#"column "{text}" does not exist"#)
                    } else {
                        format!(r#"column "{text}" of relation "{}" does not exist"#, name.table)
                    };
                    if matches!(action.change, ColumnChange::Drop { if_exists: true, .. }) {
                        notices.push((SqlState::UNDEFINED_COLUMN, format!("{msg}, skipping")));
                        continue;
                    }
                    return Err(Diagnostic::error(SqlState::UNDEFINED_COLUMN, msg).into());
                };
                match action.change {
                    ColumnChange::Rename(_, to) => {
                        if live(to).is_some() {
                            return Err(duplicate(std::str::from_utf8(to)?).into());
                        }
                        schema.columns[index].definition.name = to.to_vec();
                    }
                    ColumnChange::Drop { .. } => {
                        changes.dropped.push((index, action.behavior));
                        schema.columns[index].lifetime.dropped = Some(schema.generation);
                    }
                    ColumnChange::Type { data_type, collation, .. } => {
                        changes.retyped.insert(schema.columns[index].definition.storage.id);
                        let next = bind_type(resolver, &schema.columns[index].definition, data_type, collation)?;
                        crate::retype_column(&mut schema.columns[index], next);
                    }
                    _ => return Err(sql_error::syntax()),
                }
            }
            Ok(changes)
        },
        |ty, sql| {
            let snapshot = ddl.storage.view()?;
            let resolver = ddl.catalog.resolver(snapshot.as_ref()).with_search_path(ddl.path);
            let syntax = crate::expressions::parse_stored(runtime, name.schema, sql)?;
            super::domain::bind_predicate(runtime, name, resolver, ty, syntax.root()).map_err(|error| {
                match error.downcast::<sql_error::LocatedDiagnostic>() {
                    Ok(located) => located.diagnostic.into(),
                    Err(error) => error,
                }
            })
        },
        |table| {
            use crate::table::alter::{AlterTable, AlterTableCmd};
            let target = TableReference { schema: Some(table.schema.as_bytes()), name: table.table.as_bytes() };
            let commands = actions.iter().map(|a| AlterTableCmd::Column(a.change)).collect();
            let changes = AlterTable {
                origin: crate::table::alter::AlterOrigin::Composite,
                only: false,
                if_exists: false,
                commands,
            };
            crate::table::alter_table::execute(ddl, runtime, target, changes, &mut table_notices)
        },
    )?;
    crate::notices::report_dropped(dropped, notices);
    notices.0.extend(table_notices.0);
    Ok(())
}

fn new_attribute(
    resolver: catalog::Resolver<'_, '_>,
    definition: &parser::Node,
) -> error::Result<catalog_types::column_history::ColumnDefinition> {
    let field = definition.as_column_definition().ok_or_else(sql_error::unsupported)?;
    let (mut column, constraints) =
        crate::table::columns::bind_added_column(definition).map_err(crate::types::column_error)?;
    crate::types::resolve_column_declaration(resolver, field.data_type, field.attributes, &mut column)?;
    if !column.nullable
        || column.key_position != 0
        || !constraints.generated.is_empty()
        || !constraints.foreign_keys.is_empty()
        || !constraints.unique.is_empty()
        || !constraints.checks.is_empty()
        || field.attributes.iter().any(|n| n.kind() == parser::NodeKind::ColumnDefault)
        || column.sql_type.as_ref().is_some_and(|t| {
            t.base_type().builtin().is_none() && t.base_type().range_subtype().is_none()
        })
    {
        return Err(sql_error::unsupported());
    }
    Ok(column)
}
