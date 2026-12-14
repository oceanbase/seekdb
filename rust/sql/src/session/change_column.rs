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
use parser::Node;
use row_data::Value;
use std::ops::Bound::Unbounded;
use engine::{Mutation, ScanRange, Transaction, WriteTarget};

impl Session {
    /// A schema revision and the matching row images must become visible together.
    pub(super) fn with_schema_change(
        &mut self,
        operation: impl FnOnce(&Self, &Transaction) -> Result<(), QueryError>,
    ) -> Result<(), QueryError> {
        self.check_ddl_access()?;
        if let Some(tx) = &self.active {
            let engine = self.instance.engine().transaction_engine();
            let point = engine.savepoint(tx).map_err(QueryError::Transaction)?;
            let result = operation(self, tx);
            if result.is_err() {
                engine.rollback_to(tx, &point).map_err(QueryError::Transaction)?;
            }
            engine
                .release_savepoint(tx, &point)
                .map_err(QueryError::Transaction)?;
            result
        } else {
            let tx = self.begin_transaction(false)?;
            let result = operation(self, &tx)
                .and_then(|()| self.instance.commit_client(&tx).map_err(QueryError::catalog));
            if result.is_err() {
                let _ = self.instance.engine().abort(&tx);
            }
            result
        }
    }

    /// Scan after staging the schema change, using the prior layout to decode existing rows.
    pub(super) fn validate_rows(
        &self,
        tx: &Transaction,
        catalog: &native_catalog::relation::Table,
        old: &Table,
        mut validate: impl FnMut(&[Value]) -> Result<(), QueryError>,
    ) -> Result<(), QueryError> {
        let snapshot = self
            .instance
            .engine()
            .snapshot(Some(tx))
            .map_err(QueryError::Transaction)?;
        for tablet in catalog.data_tablets() {
            let pinned = self
                .instance
                .pin_table(&snapshot, tablet, &[])
                .map_err(QueryError::catalog)?;
            let rows = pinned
                .table
                .scan(ScanRange {
                    lower: Unbounded,
                    upper: Unbounded,
                    reverse: false,
                    limit: usize::MAX,
                })
                .map_err(QueryError::tablet)?;
            for row in rows {
                let (key, row) = row.map_err(QueryError::tablet)?;
                validate(&old.decode_values(&key, &row.value)?)?;
            }
        }
        Ok(())
    }

    pub(super) fn set_persistence(
        &mut self,
        target: TableReference<'_>,
        unlogged: bool,
    ) -> Result<(), QueryError> {
        self.with_schema_change(|session, tx| {
            let name = table_name(session.database.as_bytes(), target)?;
            let snapshot = session
                .instance
                .engine()
                .snapshot(Some(tx))
                .map_err(QueryError::Transaction)?;
            let table = session
                .instance
                .find_table(&snapshot, name)
                .map_err(QueryError::catalog)?
                .ok_or_else(|| {
                    QueryError::semantic("42P01", format!("relation {:?} does not exist", name.table))
                })?;
            let revise = |source: &[u8]| -> Result<Vec<u8>, QueryError> {
                let sql = parser::parse(
                    source,
                    parser::SqlMode::postgres(),
                    parser::ParseMode::Sql,
                    parser::StackBounds {
                        low: 0,
                        high: usize::MAX,
                    },
                )
                .map_err(|_| QueryError::InvalidRow)?;
                let create = sql.root().create_table().ok_or(QueryError::Unsupported)?;
                if create.partition.is_some() {
                    let action = if unlogged { "UNLOGGED" } else { "LOGGED" };
                    return Err(QueryError::semantic(
                        "0A000",
                        format!(
                            "ALTER action SET {action} cannot be performed on relation {:?}",
                            name.table
                        ),
                    )
                    .detailed("This operation is not supported for partitioned tables."));
                }
                if create.temporary {
                    return Err(QueryError::semantic(
                        "42809",
                        "cannot change logging status of a temporary table",
                    ));
                }
                if create.unlogged == unlogged {
                    return Ok(source.to_vec());
                }
                let span = sql.root().persistence_clause().ok_or(QueryError::InvalidRow)?;
                let mut definition = source.to_vec();
                let clause: &[u8] = if unlogged { b"UNLOGGED " } else { b"" };
                definition.splice(span.start..span.end, clause.iter().copied());
                Ok(definition)
            };
            let definition = revise(&table.definition)?;
            if definition == table.definition {
                return Ok(());
            }
            let original = match table.postgres_definition.as_deref() {
                Some(source) if source != table.definition => revise(source)?,
                _ => definition.clone(),
            };
            session
                .instance
                .revise_table_definitions(Some(tx), name, table.revision, &definition, &original)
                .map_err(QueryError::catalog)
        })
    }

    pub(super) fn change_column(
        &mut self,
        target: TableReference<'_>,
        column: &[u8],
        addition: Option<&Node>,
        if_exists: bool,
        conditional: bool,
        source: &[u8],
    ) -> Result<(), QueryError> {
        let database = self.database.clone();
        let name = table_name(database.as_bytes(), target)?;
        let relation = name.table;
        let label = std::str::from_utf8(column).map_err(|_| QueryError::Syntax)?;
        let snapshot = self
            .instance
            .engine()
            .snapshot(self.active.as_ref())
            .map_err(QueryError::Transaction)?;
        let Some(table) = self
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
        let requires_rewrite = addition
            .and_then(Node::as_column_definition)
            .is_some_and(|field| {
                field.generation != parser::ColumnGeneration::None
                    || field
                        .attributes
                        .iter()
                        .any(|attr| attr.kind() == parser::NodeKind::ColumnDefault)
            });
        if requires_rewrite || addition.is_none() {
            if let Some(view) = super::view::dependent(&self.instance, &snapshot, name.database, relation)? {
                return Err(QueryError::semantic(
                    "0A000",
                    format!(
                    "cannot alter table {relation:?} because rule _RETURN on view {view} uses its row type"),
                ));
            }
        }
        let parsed = parse(&table.definition, self.compile_settings())?;
        let Statement::Ddl {
            command: DdlStatement::CreateTable(create),
            ..
        } = parsed.classify::<QueryError>().map_err(QueryError::plan)?
        else {
            return Err(QueryError::InvalidRow);
        };
        let elements = create
            .bind_elements_for_storage::<QueryError>(true)
            .map_err(QueryError::plan)?;
        let slot = elements
            .columns
            .iter()
            .position(|field| catalog_metadata::name_matches(false, &field.name, column));
        if addition.is_some() && matches!(label, "xmin" | "xmax" | "cmin" | "cmax" | "ctid" | "tableoid") {
            return Err(QueryError::semantic(
                "42701",
                format!("column name {label:?} conflicts with a system column name"),
            ));
        }
        if slot.is_some() == addition.is_some() {
            let (code, reason) = if addition.is_some() {
                ("42701", "already exists")
            } else {
                ("42703", "does not exist")
            };
            let message = format!("column {label:?} of relation {relation:?} {reason}");
            if conditional {
                self.notices.push(format!("{message}, skipping"));
                return Ok(());
            }
            return Err(QueryError::semantic(code, message));
        }
        if let Some(slot) = slot {
            if elements.partition.is_some_and(|part| part.slot == slot) {
                return Err(QueryError::semantic("0A000", format!("cannot drop column {label:?} because it is part of the partition key of relation {relation:?}")));
            }
            if elements.columns[slot].key_position != 0 || (table.schema.is_empty() && !table.indexes.is_empty()) {
                return Err(QueryError::Unsupported);
            }
        }
        if elements.partition.is_some()
            && self
                .instance
                .list_tables(&snapshot, name.database)
                .map_err(QueryError::catalog)?
                .iter()
                .any(|child| {
                    child
                        .table
                        .postgres_definition
                        .as_deref()
                        .and_then(super::partition::parent_name)
                        .as_deref()
                        == Some(relation)
                })
        {
            return Err(QueryError::Unsupported);
        }
        let field = addition
            .map(|node| {
                source
                    .get(node.span().start..node.span().end)
                    .ok_or(QueryError::Syntax)
            })
            .transpose()?;
        let definition = edit_columns(&table.definition, column, field)?;
        let original = match table.postgres_definition.as_deref() {
            Some(text) if text != table.definition => edit_columns(text, column, field)?,
            _ => definition.clone(),
        };
        if !table.schema.is_empty() {
            let change = match addition {
                Some(node) => crate::ColumnChange::Add(binding::ddl::bind_added_column(node).map_err(|_| QueryError::Unsupported)?),
                None => crate::ColumnChange::Drop(column),
            };
            return self.alter_column(target, change, Some((&definition, &original)));
        }
        let revised = parse(&definition, self.compile_settings())?;
        let Statement::Ddl {
            command: DdlStatement::CreateTable(revised),
            ..
        } = revised.classify::<QueryError>().map_err(QueryError::plan)?
        else {
            return Err(QueryError::InvalidRow);
        };
        let columns = revised
            .bind_elements_for_storage::<QueryError>(true)
            .map_err(QueryError::plan)?
            .columns;
        if columns.iter().filter(|column| column.key_position != 0).count()
            != elements
                .columns
                .iter()
                .filter(|column| column.key_position != 0)
                .count()
        {
            return Err(QueryError::Unsupported);
        }
        let required = columns.last().is_some_and(|field| !field.nullable);
        let layout = Table::layout_for(columns)?;
        let checks = layout.checks(&revised)?;
        let access = Access { dependencies: None,
            instance: &self.instance,
            snapshot,
            database: database.as_bytes(),
        };
        let old = access.table(target)?;
        access.records(&revised)?;
        let mut dependents = Vec::new();
        for owner in self
            .instance
            .list_tables(&access.snapshot, name.database)
            .map_err(QueryError::catalog)?
        {
            let fields = crate::rows::record::dependencies(&owner.table, relation)?;
            if let Some((_, field)) = fields.first() {
                if addition.is_some()
                    && layout
                        .default(elements.columns.len())
                        .is_some_and(|v| *v != Value::Null)
                {
                    return Err(QueryError::semantic(
                        "0A000",
                        format!(
                            "cannot alter table {relation:?} because column \"{}.{field}\" uses its row type",
                            owner.name
                        ),
                    ));
                }
                let target = TableReference {
                    database: None,
                    name: owner.name.as_bytes(),
                };
                dependents.push((access.table(target)?, owner, fields));
            }
        }
        self.with_schema_change(|session, tx| {
            session
                .instance
                .revise_table_definitions(Some(tx), name, table.revision, &definition, &original)
                .map_err(QueryError::catalog)?;
            session.rewrite_columns(tx, &table, &old, |mut values| {
                if let Some(slot) = slot {
                    values.remove(slot);
                } else {
                    let value = layout.default(values.len()).cloned().unwrap_or(Value::Null);
                    if required && value == Value::Null {
                        return Err(QueryError::semantic(
                            "23502",
                            format!("column {label:?} of relation {relation:?} contains null values"),
                        ));
                    }
                    values.push(value);
                }
                for check in &checks {
                    if check.validated && !check.accepts(&values)? {
                        return Err(QueryError::semantic(
                            "23514",
                            format!(
                                "check constraint {:?} of relation {relation:?} is violated by some row",
                                check.name
                            ),
                        ));
                    }
                }
                Table::encode_values(&layout, &values)
            })?;
            // Change the dependent schema revision too, so writers with the old row type cannot commit.
            for (prior, owner, fields) in &dependents {
                let target = native_catalog::TableName {
                    database: name.database,
                    table: &owner.name,
                };
                session
                    .instance
                    .revise_table_in(tx, target, owner.table.revision, &owner.table.definition)
                    .map_err(QueryError::catalog)?;
                let snapshot = session
                    .instance
                    .engine()
                    .snapshot(Some(tx))
                    .map_err(QueryError::Transaction)?;
                let revised = Access { dependencies: None,
                    instance: &session.instance,
                    snapshot,
                    database: database.as_bytes(),
                }
                .table(TableReference {
                    database: None,
                    name: owner.name.as_bytes(),
                })?;
                session.rewrite_columns(tx, &owner.table, prior, |mut values| {
                    for (field, _) in fields {
                        crate::rows::record::change_field(&mut values[*field], elements.columns.len(), slot)?;
                    }
                    revised.encode(&values)
                })?;
            }
            Ok(())
        })
    }

    fn rewrite_columns(
        &self,
        tx: &Transaction,
        table: &native_catalog::relation::Table,
        old: &Table,
        mut encode: impl FnMut(Vec<Value>) -> Result<Vec<u8>, QueryError>,
    ) -> Result<(), QueryError> {
        let engine = self.instance.engine();
        let snapshot = engine.snapshot(Some(tx)).map_err(QueryError::Transaction)?;
        let schema_version = Some(table.revision.checked_add(1).ok_or(QueryError::InvalidRow)?);
        for tablet in table.data_tablets() {
            let pinned = self
                .instance
                .pin_table(&snapshot, tablet, &[])
                .map_err(QueryError::catalog)?;
            let scan = pinned
                .table
                .scan(ScanRange {
                    lower: Unbounded,
                    upper: Unbounded,
                    reverse: false,
                    limit: usize::MAX,
                })
                .map_err(QueryError::tablet)?;
            let statement = engine.begin_statement(tx).map_err(QueryError::Transaction)?;
            let result: Result<(), QueryError> = (|| {
                for row in scan {
                    let (key, row) = row.map_err(QueryError::tablet)?;
                    let after = encode(old.decode_values(&key, &row.value)?)?;
                    engine
                        .write_in_statement(
                            tx,
                            &statement,
                            WriteTarget {
                                tablet,
                                schema_version,
                            },
                            Mutation::update(&key, &after, &row.value),
                        )
                        .map_err(QueryError::tablet)?;
                }
                Ok(())
            })();
            engine
                .end_statement(tx, &statement, result.is_err())
                .map_err(QueryError::Transaction)?;
            result?;
        }
        Ok(())
    }
}

fn edit_columns(definition: &[u8], column: &[u8], addition: Option<&[u8]>) -> Result<Vec<u8>, QueryError> {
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
    let elements = parsed
        .root()
        .create_table()
        .ok_or(QueryError::InvalidRow)?
        .elements;
    let start = elements.first().ok_or(QueryError::Unsupported)?.span().start;
    let end = elements.last().ok_or(QueryError::Unsupported)?.span().end;
    let mut fields = Vec::new();
    for element in elements {
        if addition.is_none() && element.as_column_definition().is_some_and(|field| {
            matches!(parser::name_parts(field.name), [name] if catalog_metadata::name_matches(false, name.as_text(), column))
        }) {
            continue;
        }
        fields.push(&definition[element.span().start..element.span().end]);
    }
    if addition.is_none() && fields.len() == elements.len() {
        return Err(QueryError::Unsupported);
    }
    fields.extend(addition);
    let mut result = definition.to_vec();
    result.splice(start..end, fields.join(&b','));
    Ok(result)
}
