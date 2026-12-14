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

use super::{
    parse, table_name, Access, DdlStatement, QueryError, Session, SettingsResult, Statement, TableReference,
};
use catalog_metadata::{Column, ColumnType, ColumnVisibility};
use native_catalog::{relation::DefinitionKind, TableName};
use row_data::Value;
use crate::compiler::{QuerySource, RecordProjection};
use sql_types::{column::ScalarType, DomainType, IntegerType, IntegerWidth};

fn projections<'a>(
    parsed: &'a crate::compiler::ParsedStatement<'_>,
) -> Result<Vec<RecordProjection<'a>>, QueryError> {
    match parsed.classify::<QueryError>().map_err(QueryError::plan)? {
        Statement::Ddl {
            command: DdlStatement::CreateView { projections, .. },
            ..
        } => Ok(projections),
        _ => Err(QueryError::InvalidRow),
    }
}

pub(super) fn dependent(
    instance: &crate::RowStore,
    snapshot: &engine::Snapshot,
    database: &str,
    relation: &str,
) -> Result<Option<String>, QueryError> {
    for (name, source) in instance
        .list_definitions(DefinitionKind::View, snapshot, database)
        .map_err(QueryError::catalog)?
    {
        let parsed = parse(&source, crate::compiler::CompileSettings::postgres())?;
        if projections(&parsed)?
            .iter()
            .any(|column| column.relation == Some(relation.as_bytes()))
        {
            return Ok(Some(name));
        }
    }
    Ok(None)
}

fn evaluate(
    access: &Access<'_>,
    projections: &[RecordProjection<'_>],
    stored: bool,
) -> Result<(Vec<Column>, Vec<Value>), QueryError> {
    let mut columns = Vec::new();
    let mut row = Vec::new();
    for (slot, item) in projections.iter().enumerate() {
        if columns.iter().any(|column: &Column| column.name == item.name) {
            return Err(QueryError::semantic(
                "42701",
                format!(
                    "column {:?} specified more than once",
                    String::from_utf8_lossy(item.name)
                ),
            ));
        }
        let (scalar, value) = if let Some(target) = item.relation {
            let record = access.record(0, target)?;
            (
                ScalarType::Domain(DomainType::Record),
                record.literal(item.literal, stored)?,
            )
        } else if item.integer {
            let number = std::str::from_utf8(item.literal)
                .ok()
                .and_then(|s| s.parse::<i64>().ok())
                .ok_or_else(|| QueryError::semantic("22003", "integer out of range"))?;
            let width = if i32::try_from(number).is_ok() {
                IntegerWidth::Bits32
            } else {
                IntegerWidth::Bits64
            };
            (
                ScalarType::Integer(IntegerType::Signed(width)),
                Value::Signed(number),
            )
        } else {
            (
                ScalarType::Text,
                Value::Text(item.literal.into(), DomainType::Record.text_type()),
            )
        };
        row.push(value);
        columns.push(Column {
            id: slot as u64,
            name: item.name.to_vec(),
            visibility: ColumnVisibility::Visible,
            not_null_for_read: true,
            auto_increment: false,
            generated: false,
            ty: ColumnType {
                scalar,
                nullable: false,
                precision: 0,
                scale: 0,
                length: 0,
                length_in_characters: false,
                collation: if item.integer { 63 } else { 46 },
            },
        });
    }
    Ok((columns, row))
}

pub(crate) fn scalar_fields(access: &Access<'_>, source: &[u8]) -> Result<Vec<Column>, QueryError> {
    let parsed = parse(source, crate::compiler::CompileSettings::postgres())?;
    let items = projections(&parsed)?;
    if items.iter().any(|item| item.relation.is_some()) {
        return Err(QueryError::Unsupported);
    }
    Ok(evaluate(access, &items, true)?.0)
}

pub(super) fn dependent_type(
    instance: &crate::RowStore,
    snapshot: &engine::Snapshot,
    name: TableName<'_>,
) -> Result<Option<String>, QueryError> {
    for (owner, source) in instance
        .list_definitions(DefinitionKind::Composite, snapshot, name.database)
        .map_err(QueryError::catalog)?
    {
        let parsed = parse(&source, crate::compiler::CompileSettings::postgres())?;
        if let Statement::Ddl {
            command: DdlStatement::CreateComposite(def),
            ..
        } = parsed.classify::<QueryError>().map_err(QueryError::plan)?
        {
            if def
                .row_types()
                .any(|(_, _, target)| target == name.table.as_bytes())
            {
                return Ok(Some(owner));
            }
        }
    }
    Ok(None)
}

fn check_dependents(
    instance: &crate::RowStore,
    snapshot: &engine::Snapshot,
    name: TableName<'_>,
) -> Result<(), QueryError> {
    let blocked = || {
        QueryError::semantic(
            "2BP01",
            format!("cannot drop {} because other objects depend on it", name.table),
        )
    };
    if dependent_type(instance, snapshot, name)?.is_some()
        || dependent(instance, snapshot, name.database, name.table)?.is_some()
    {
        return Err(blocked());
    }
    for owner in instance
        .list_tables(snapshot, name.database)
        .map_err(QueryError::catalog)?
    {
        if !crate::rows::record::dependencies(&owner.table, name.table)?.is_empty() {
            return Err(blocked());
        }
    }
    Ok(())
}

impl Session {
    pub(super) fn create_composite(
        &mut self,
        def: crate::compiler::CreateTable<'_>,
        source: &[u8],
    ) -> Result<(), QueryError> {
        self.with_schema_change(|session, tx| {
            let name = table_name(session.database.as_bytes(), def.target)?;
            let access = Access { dependencies: None,
                instance: &session.instance,
                database: name.database.as_bytes(),
                snapshot: session
                    .instance
                    .engine()
                    .snapshot(Some(tx))
                    .map_err(QueryError::Transaction)?,
            };
            def.bind_elements_for_storage::<QueryError>(true)
                .map_err(QueryError::plan)?;
            access.records(&def)?;
            session
                .instance
                .change_definition(DefinitionKind::Composite, tx, name, Some(source), false)
                .map_err(|e| match e {
                    native_catalog::Error::TableExists => {
                        QueryError::semantic("42710", format!("type {:?} already exists", name.table))
                    }
                    other => QueryError::catalog(other),
                })
        })
    }

    pub(super) fn drop_composite(&mut self, target: TableReference<'_>) -> Result<(), QueryError> {
        self.with_schema_change(|session, tx| {
            let name = table_name(session.database.as_bytes(), target)?;
            let snapshot = session
                .instance
                .engine()
                .snapshot(Some(tx))
                .map_err(QueryError::Transaction)?;
            check_dependents(&session.instance, &snapshot, name)?;
            session
                .instance
                .change_definition(DefinitionKind::Composite, tx, name, None, false)
                .map_err(|e| match e {
                    native_catalog::Error::TableNotFound => {
                        QueryError::semantic("42704", format!("type {:?} does not exist", name.table))
                    }
                    other => QueryError::catalog(other),
                })
        })
    }

    pub(super) fn create_view(
        &mut self,
        target: TableReference<'_>,
        projections: &[RecordProjection<'_>],
        source: &[u8],
        replace: bool,
    ) -> Result<(), QueryError> {
        self.with_schema_change(|session, tx| {
            let database = session.database.as_bytes();
            let name = table_name(database, target)?;
            let snapshot = session
                .instance
                .engine()
                .snapshot(Some(tx))
                .map_err(QueryError::Transaction)?;
            let access = Access { dependencies: None,
                instance: &session.instance,
                snapshot,
                database: name.database.as_bytes(),
            };
            let columns = evaluate(&access, projections, false)?.0;
            if replace {
                if let Some(old) = access
                    .instance
                    .find_definition(DefinitionKind::View, &access.snapshot, name)
                    .map_err(QueryError::catalog)?
                {
                    let parsed = parse(&old, crate::compiler::CompileSettings::postgres())?;
                    let previous = self::projections(&parsed)?;
                    let original = evaluate(&access, &previous, true)?.0;
                    if original.len() > columns.len() {
                        return Err(QueryError::semantic("42P16", "cannot drop columns from view"));
                    }
                    for (i, column) in original.iter().enumerate() {
                        if column.name != columns[i].name
                            || column.ty.scalar != columns[i].ty.scalar
                            || previous[i].relation != projections[i].relation
                        {
                            return Err(QueryError::semantic(
                                "42P16",
                                format!(
                                    "cannot change view column {:?}",
                                    String::from_utf8_lossy(&column.name)
                                ),
                            ));
                        }
                    }
                }
            }
            session
                .instance
                .change_definition(DefinitionKind::View, tx, name, Some(source), replace)
                .map_err(|error| match error {
                    native_catalog::Error::TableExists => {
                        QueryError::semantic("42P07", format!("relation {:?} already exists", name.table))
                    }
                    other => QueryError::catalog(other),
                })
        })
    }

    pub(super) fn drop_view(
        &mut self,
        target: TableReference<'_>,
        if_exists: bool,
    ) -> Result<(), QueryError> {
        self.with_schema_change(|session, tx| {
            let name = table_name(session.database.as_bytes(), target)?;
            let snapshot = session
                .instance
                .engine()
                .snapshot(Some(tx))
                .map_err(QueryError::Transaction)?;
            check_dependents(&session.instance, &snapshot, name)?;
            match session
                .instance
                .change_definition(DefinitionKind::View, tx, name, None, false)
            {
                Ok(()) => Ok(()),
                Err(native_catalog::Error::TableNotFound) if if_exists => Ok(()),
                Err(native_catalog::Error::TableNotFound) => Err(QueryError::semantic(
                    "42P01",
                    format!("view {:?} does not exist", name.table),
                )),
                Err(error) => Err(QueryError::catalog(error)),
            }
        })
    }

    pub(super) fn read_view(
        &self,
        database: &[u8],
        target: TableReference<'_>,
        query: QuerySource<'_>,
    ) -> Result<Option<SettingsResult>, QueryError> {
        let name = table_name(database, target)?;
        let access = self.read_access(name.database.as_bytes())?;
        let Some(source) = self
            .instance
            .find_definition(DefinitionKind::View, &access.snapshot, name)
            .map_err(QueryError::catalog)?
        else {
            return Ok(None);
        };
        let parsed = parse(&source, self.compile_settings())?;
        let (columns, row) = evaluate(&access, &projections(&parsed)?, true)?;
        crate::settings_view::select_rows(
            database,
            query,
            name.database.as_bytes(),
            target.name,
            columns,
            vec![row],
        )
        .map(Some)
    }
}
