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

use super::{parse, table_name, Access, DdlStatement, QueryError, Session, Statement, Table, TableReference};
use engine_runtime::TableName;
use parser::{AlterConstraintSyntax, Node};

fn syntax(source: &[u8]) -> Result<parser::Parsed, QueryError> {
    parser::parse(
        source,
        parser::SqlMode::default(),
        parser::ParseMode::Sql,
        parser::StackBounds {
            low: 0,
            high: usize::MAX,
        },
    )
    .map_err(|_| QueryError::Unsupported)
}

fn fragment<'a>(source: &'a [u8], node: &Node) -> Result<&'a [u8], QueryError> {
    let span = node.span();
    source.get(span.start..span.end).ok_or(QueryError::InvalidRow)
}

fn merge_check(
    definition: &[u8],
    source: &[u8],
    addition: &Node,
    inherited: bool,
    notices: &mut Vec<String>,
) -> Result<Vec<u8>, QueryError> {
    let parsed = syntax(definition)?;
    let table = parsed.root().create_table().ok_or(QueryError::InvalidRow)?;
    let check = addition.check_constraint().ok_or(QueryError::Syntax)?;
    if let Some(name) = check.name {
        for existing in table.elements.iter().filter_map(Node::check_constraint) {
            if existing.name != Some(name) {
                continue;
            }
            let label = String::from_utf8_lossy(name);
            if inherited
                && fragment(definition, existing.expression)?.trim_ascii()
                    == fragment(source, check.expression)?.trim_ascii()
            {
                notices.push(format!("merging constraint {label:?} with inherited definition"));
                return Ok(definition.to_vec());
            }
            let relation = String::from_utf8_lossy(table.name.table.as_text());
            return Err(QueryError::semantic(
                "42710",
                format!("constraint {label:?} for relation {relation:?} already exists"),
            ));
        }
    }
    let end = table.elements.last().ok_or(QueryError::Unsupported)?.span().end;
    let mut revised = definition.to_vec();
    revised.splice(end..end, [b", ".as_slice(), fragment(source, addition)?].concat());
    Ok(revised)
}

fn remove_check(definition: &[u8], name: &[u8]) -> Result<Vec<u8>, QueryError> {
    let parsed = syntax(definition)?;
    let table = parsed.root().create_table().ok_or(QueryError::InvalidRow)?;
    let mut revised = definition.to_vec();
    for (index, element) in table.elements.iter().enumerate() {
        if element
            .check_constraint()
            .is_some_and(|check| check.name == Some(name))
        {
            let range = if index > 0 {
                table.elements[index - 1].span().end..element.span().end
            } else {
                element.span().start..table.elements.get(1).ok_or(QueryError::InvalidRow)?.span().start
            };
            revised.drain(range);
            return Ok(revised);
        }
        if let Some(field) = element.as_column_definition() {
            for attr in field.attributes {
                if attr
                    .check_constraint()
                    .is_some_and(|check| check.name == Some(name))
                {
                    revised.drain(attr.span().start..attr.span().end);
                    return Ok(revised);
                }
            }
        }
    }
    let name = String::from_utf8_lossy(name);
    let relation = String::from_utf8_lossy(table.name.table.as_text());
    Err(QueryError::semantic(
        "42704",
        format!("constraint {name:?} of relation {relation:?} does not exist"),
    ))
}

pub(super) fn partition_checks(
    mut definition: Vec<u8>,
    source: &[u8],
    parent: &[u8],
    notices: &mut Vec<String>,
) -> Result<Vec<u8>, QueryError> {
    let parsed = syntax(parent)?;
    let table = parsed.root().create_table().ok_or(QueryError::InvalidRow)?;
    for check in table
        .elements
        .iter()
        .filter(|node| node.check_constraint().is_some())
    {
        definition = merge_check(&definition, parent, check, true, notices)?;
    }
    if let Ok(child) = syntax(source) {
        if let Some(partition) = child.root().create_partition() {
            for check in partition.checks() {
                definition = merge_check(&definition, source, check, true, notices)?;
            }
        }
    }
    Ok(definition)
}

impl Session {
    pub(super) fn alter_checks(
        &mut self,
        target: TableReference<'_>,
        actions: &[Node],
        if_exists: bool,
        source: &[u8],
    ) -> Result<(), QueryError> {
        self.check_ddl_access()?;
        let database = self.database.clone();
        let name = table_name(database.as_bytes(), target)?;
        let snapshot = self
            .instance
            .engine()
            .snapshot(self.active.as_ref())
            .map_err(QueryError::Transaction)?;
        let Some(root) = self
            .instance
            .find_table(&snapshot, name)
            .map_err(QueryError::storage)?
        else {
            if if_exists {
                self.notices
                    .push(format!("relation {:?} does not exist, skipping", name.table));
                return Ok(());
            }
            return Err(QueryError::semantic(
                "42P01",
                format!("relation {:?} does not exist", name.table),
            ));
        };
        let tables = self
            .instance
            .list_tables(&snapshot, name.database)
            .map_err(QueryError::storage)?;
        let mut children = Vec::new();
        super::collect_partition_children(&tables, name.table, &mut children);
        let parent = root
            .postgres_definition
            .as_deref()
            .and_then(super::postgres_ddl::partition_parent)
            .and_then(|parent| tables.iter().find(|item| item.name == parent));
        let instance = self.instance.clone();
        let access = Access {
            instance: &instance,
            snapshot: snapshot.clone(),
            database: name.database.as_bytes(),
        };
        let mut revisions = Vec::new();
        let mut notices = Vec::new();
        for relation in std::iter::once(name.table).chain(children.iter().map(String::as_str)) {
            let catalog = tables
                .iter()
                .find(|item| item.name == relation)
                .ok_or(QueryError::UnknownTable)?;
            let table = &catalog.table;
            let mut definition = table.definition.clone();
            let mut validate = false;
            for action in actions {
                match action.alter_constraint().ok_or(QueryError::Unsupported)? {
                    AlterConstraintSyntax::AddCheck(check) => {
                        if check.no_inherit && relation != name.table {
                            continue;
                        }
                        definition =
                            merge_check(&definition, source, action, relation != name.table, &mut notices)?;
                        validate |= check.enforced && check.not_valid.is_none();
                    }
                    AlterConstraintSyntax::Validate(label) => {
                        let parsed = syntax(&definition)?;
                        let create = parsed.root().create_table().ok_or(QueryError::InvalidRow)?;
                        let check = create
                            .elements
                            .iter()
                            .filter_map(Node::check_constraint)
                            .find(|check| check.name == Some(label))
                            .ok_or_else(|| {
                                let label = String::from_utf8_lossy(label);
                                QueryError::semantic(
                                    "42704",
                                    format!("constraint {label:?} of relation {relation:?} does not exist"),
                                )
                            })?;
                        if !check.enforced {
                            return Err(QueryError::semantic(
                                "42809",
                                "cannot validate NOT ENFORCED constraint",
                            ));
                        }
                        if let Some(span) = check.not_valid {
                            definition.drain(span.start..span.end);
                            validate = true;
                        }
                    }
                    AlterConstraintSyntax::DropNamed(constraint) => {
                        if let Some(parent) = parent {
                            let parsed = syntax(&parent.table.definition)?;
                            if parsed.root().create_table().is_some_and(|create| {
                                create
                                    .elements
                                    .iter()
                                    .filter_map(Node::check_constraint)
                                    .any(|check| check.name == Some(constraint))
                            }) {
                                let label = String::from_utf8_lossy(constraint);
                                return Err(QueryError::semantic(
                                    "0A000",
                                    format!(
                                        "cannot drop inherited constraint {label:?} of relation {relation:?}"
                                    ),
                                ));
                            }
                        }
                        definition = remove_check(&definition, constraint)?;
                    }
                    _ => return Err(QueryError::Unsupported),
                }
            }
            let parsed = parse(&definition, self.compile_settings())?;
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
            let checks = Table::layout_for(columns)?.checks(&create)?;
            revisions.push((catalog, definition, validate, checks));
        }
        self.with_schema_change(|session, tx| {
            for (catalog, definition, validate, checks) in revisions {
                let display = catalog
                    .table
                    .postgres_definition
                    .as_deref()
                    .filter(|source| super::postgres_ddl::is_partition_of(source))
                    .unwrap_or(&definition);
                session.instance
                    .revise_table_definitions(
                        Some(tx),
                        TableName {
                            database: name.database,
                            table: &catalog.name,
                        },
                        catalog.table.revision,
                        &definition,
                        display,
                    )
                    .map_err(QueryError::storage)?;

                if validate {
                    let relation = catalog.name.as_str();
                    let old = access.table(TableReference { database: None, name: relation.as_bytes() })?;
                    session.validate_rows(tx, &catalog.table, &old, |values| {
                        for check in &checks {
                            if check.validated && !check.accepts(values)? {
                                let label = &check.name;
                                let reason = format!("check constraint {label:?} of relation {relation:?} is violated by some row");
                                return Err(QueryError::semantic("23514", reason));
                            }
                        }
                        Ok(())
                    })?;
                }
            }
            Ok(())
        })?;
        self.notices.extend(notices);
        Ok(())
    }
}
