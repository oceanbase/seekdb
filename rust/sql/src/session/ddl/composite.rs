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
use super::column_changes::bind_type;
use super::{Ddl, Notices, Session};
use crate::ddl::alter::AttributeAction;
use crate::{ColumnChange, TableReference};
use sql_error::{Diagnostic, SqlState};

pub(super) fn type_source<'a>(
    resolver: catalog::Resolver<'_, 'a>,
    ty: TableReference<'a>,
) -> error::Result<catalog::TableName<'a>> {
    let name = crate::rows::table_name(ty)?;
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
    Err(Diagnostic::error(
        SqlState::WRONG_OBJECT_TYPE,
        format!("type {} is not a composite type", name.table),
    )
    .into())
}

impl Session {
    pub(super) fn alter_composite(
        &self,
        ddl: &Ddl<'_>,
        target: TableReference<'_>,
        actions: Vec<AttributeAction<'_>>,
        notices: &mut Notices,
    ) -> error::Result<()> {
        let snapshot = self.instance.engine().catalog_snapshot(ddl.storage().transaction())?;
        let resolver = self
            .instance
            .catalog()?
            .resolver(&snapshot)
            .with_search_path(self.search_path());
        let name = crate::rows::table_name(target)?;
        let owner = resolver.relation(name)?.ok_or_else(|| {
            Diagnostic::error(
                SqlState::UNDEFINED_TABLE,
                format!(r#"relation "{}" does not exist"#, name.table),
            )
        })?;
        let duplicate = |field: &str| {
            Diagnostic::error(
                SqlState::DUPLICATE_COLUMN,
                format!(
                    r#"column "{field}" of relation "{}" already exists"#,
                    name.table
                ),
            )
        };
        let mut table_notices = Notices::default();
        let cascade = actions
            .iter()
            .all(|a| a.behavior == ddl::DropBehavior::Cascade);
        let dropped = ddl.alter_composite(
            owner.name(),
            cascade,
            self.search_path(),
            |schema| {
                let mut changes = ddl::CompositeChanges::default();
                for action in &actions {
                    let live = |field: &[u8]| {
                        schema.columns.iter().position(|c| {
                            c.lifetime.contains(schema.generation) && c.definition.name == field
                        })
                    };
                    let field = match action.change {
                        ColumnChange::Add {
                            definition, name, ..
                        } => {
                            if live(name).is_some() {
                                return Err(duplicate(std::str::from_utf8(name)?).into());
                            }
                            let column = new_attribute(resolver, definition)?;
                            ddl::append_column(schema, column, schema.generation)?;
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
                            format!(
                                r#"column "{text}" of relation "{}" does not exist"#,
                                name.table
                            )
                        };
                        if matches!(
                            action.change,
                            ColumnChange::Drop {
                                if_exists: true,
                                ..
                            }
                        ) {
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
                            ddl::retype_column(&mut schema.columns[index], next);
                        }
                        _ => return Err(sql_error::syntax()),
                    }
                }
                Ok(changes)
            },
            |ty, sql| {
                let snapshot = self.instance.engine().catalog_snapshot(ddl.storage().transaction())?;
                let resolver = self.instance.catalog()?.resolver(&snapshot).with_search_path(self.search_path());
                let syntax = crate::statement::parse_stored_expression(sql, self.compile_settings())?;
                self.bind_domain_predicate(name, resolver, ty, syntax.root()).map_err(|error| {
                    match error.downcast::<sql_error::LocatedDiagnostic>() {
                        Ok(located) => located.diagnostic.into(),
                        Err(error) => error,
                    }
                })
            },
            |table| {
                use crate::ddl::alter::{AlterTable, AlterTableCmd};
                let target = TableReference {
                    schema: Some(table.schema.as_bytes()),
                    name: table.table.as_bytes(),
                };
                let commands = actions
                    .iter()
                    .map(|a| AlterTableCmd::Column(a.change))
                    .collect();
                let changes = AlterTable {
                    origin: crate::ddl::alter::AlterOrigin::Composite,
                    only: false,
                    if_exists: false,
                    commands,
                };
                self.alter_table(ddl, target, changes, &mut table_notices, &mut None)
            },
        )?;
        super::report_dropped(dropped, notices);
        notices.0.extend(table_notices.0);
        Ok(())
    }
}

fn new_attribute(
    resolver: catalog::Resolver<'_, '_>,
    definition: &parser::Node,
) -> error::Result<catalog_types::column_history::ColumnDefinition> {
    let field = definition
        .as_column_definition()
        .ok_or_else(sql_error::unsupported)?;
    let (mut column, constraints) =
        binding::ddl::bind_added_column(definition).map_err(crate::ddl::column_error)?;
    crate::ddl::resolve_column_declaration(
        resolver,
        field.data_type,
        field.attributes,
        &mut column,
    )?;
    if !column.nullable
        || column.key_position != 0
        || !constraints.generated.is_empty()
        || !constraints.foreign_keys.is_empty()
        || !constraints.unique.is_empty()
        || !constraints.checks.is_empty()
        || field
            .attributes
            .iter()
            .any(|n| n.kind() == parser::NodeKind::ColumnDefault)
        || column.sql_type.as_ref().is_some_and(|t| t.base_type().builtin().is_none() && t.base_type().range_subtype().is_none())
    {
        return Err(sql_error::unsupported());
    }
    Ok(column)
}
