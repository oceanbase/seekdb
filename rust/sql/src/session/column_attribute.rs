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

use super::{parse, table_name, Access, DdlStatement, QueryError, Session, Statement, TableReference};
use parser::NodeKind;
use row_data::Value;
use crate::compiler::ColumnAttribute;

impl Session {
    pub(super) fn alter_column_attribute(
        &mut self,
        target: TableReference<'_>,
        column: &[u8],
        attribute: ColumnAttribute<'_>,
        if_exists: bool,
        source: &[u8],
    ) -> Result<(), QueryError> {
        self.check_ddl_access()?;
        let database = self.database.clone();
        let name = table_name(database.as_bytes(), target)?;
        let relation = name.table;
        let snapshot = self
            .instance
            .engine()
            .snapshot(self.active.as_ref())
            .map_err(QueryError::Transaction)?;
        let Some(catalog) = self
            .instance
            .find_table(&snapshot, name)
            .map_err(QueryError::catalog)?
        else {
            if if_exists {
                self.notices
                    .push(format!("relation {relation:?} does not exist, skipping"));
                return Ok(());
            }
            return Err(QueryError::semantic(
                "42P01",
                format!("relation {relation:?} does not exist"),
            ));
        };
        let settings = self.compile_settings();
        let parsed = parse(&catalog.definition, settings)?;
        let Statement::Ddl {
            command: DdlStatement::CreateTable(create),
            ..
        } = parsed.classify::<QueryError>().map_err(QueryError::plan)?
        else {
            return Err(QueryError::InvalidRow);
        };
        let columns = create
            .bind_elements_for_storage::<QueryError>(true)
            .map_err(QueryError::plan)?
            .columns;
        let label = std::str::from_utf8(column).map_err(|_| QueryError::Syntax)?;
        let slot = columns
            .iter()
            .position(|item| catalog_metadata::name_matches(false, &item.name, column))
            .ok_or_else(|| {
                QueryError::semantic(
                    "42703",
                    format!("column {label:?} of relation {relation:?} does not exist"),
                )
            })?;
        if matches!(attribute, ColumnAttribute::NotNull(false)) && columns[slot].key_position != 0 {
            return Err(QueryError::semantic(
                "42P16",
                format!("column {label:?} is in a primary key"),
            ));
        }
        let definition = revise_definition(&catalog.definition, column, attribute, source)?;
        let display = match catalog.postgres_definition.as_deref() {
            Some(original) if original != catalog.definition => {
                revise_definition(original, column, attribute, source)?
            }
            _ => definition.clone(),
        };
        let revised = parse(&definition, settings)?;
        let Statement::Ddl {
            command: DdlStatement::CreateTable(create),
            ..
        } = revised.classify::<QueryError>().map_err(QueryError::plan)?
        else {
            return Err(QueryError::InvalidRow);
        };
        let revised = create
            .bind_elements_for_storage::<QueryError>(true)
            .map_err(QueryError::plan)?;
        super::Table::layout_for(revised.columns)?;
        self.with_schema_change(|session, tx| {
            session
                .instance
                .revise_table_definitions(Some(tx), name, catalog.revision, &definition, &display)
                .map_err(QueryError::catalog)?;
            if matches!(attribute, ColumnAttribute::NotNull(true)) && columns[slot].nullable {
                let access = Access { dependencies: None,
                    instance: &session.instance,
                    snapshot: snapshot.clone(),
                    database: database.as_bytes(),
                };
                let old = access.table(target)?;
                session.validate_rows(tx, &catalog, &old, |row| {
                    if row[slot] == Value::Null {
                        return Err(QueryError::semantic(
                            "23502",
                            format!("column {label:?} of relation {relation:?} contains null values"),
                        ));
                    }
                    Ok(())
                })?;
            }
            Ok(())
        })
    }
}

// The catalog stores CREATE TABLE text. Only edit spans identified by the parser.
pub(super) fn revise_definition(
    definition: &[u8],
    column: &[u8],
    attribute: ColumnAttribute<'_>,
    source: &[u8],
) -> Result<Vec<u8>, QueryError> {
    let parsed = parser::parse(
        definition,
        parser::SqlMode::postgres(),
        parser::ParseMode::Sql,
        parser::StackBounds {
            low: 0,
            high: usize::MAX,
        },
    )
    .map_err(|_| QueryError::Unsupported)?;
    let create = parsed.root().create_table().ok_or(QueryError::InvalidRow)?;
    let field = create.elements.iter().filter_map(parser::Node::as_column_definition).find(|field| {
        matches!(parser::name_parts(field.name), [name] if catalog_metadata::name_matches(false, name.as_text(), column))
    }).ok_or(QueryError::Unsupported)?;
    let replacement: &[u8] = match attribute {
        ColumnAttribute::NotNull(true) => b"NOT NULL",
        ColumnAttribute::Default(Some(node)) => source
            .get(node.span().start..node.span().end)
            .ok_or(QueryError::Syntax)?,
        _ => b"",
    };
    let mut result = definition.to_vec();
    for node in field.attributes.iter().rev() {
        let remove = match attribute {
            ColumnAttribute::NotNull(_) => matches!(node.kind(), NodeKind::NotNull | NodeKind::Nullable),
            ColumnAttribute::Default(_) => node.kind() == NodeKind::ColumnDefault,
        };
        if remove {
            let span = node.span();
            if span.start < field.data_type.span().end || span.end <= span.start {
                return Err(QueryError::Unsupported);
            }
            result.drain(span.start..span.end);
        }
    }
    if !replacement.is_empty() {
        let offset = field.data_type.span().end;
        result.splice(offset..offset, [b" ".as_slice(), replacement, b" "].concat());
    }
    Ok(result)
}
