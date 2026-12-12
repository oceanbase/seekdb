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
use row_data::Value;
use sql_engine::{QuerySource, RecordProjection};
use sql_types::{column::ScalarType, DomainType};

fn projections<'a>(
    parsed: &'a sql_engine::ParsedStatement<'_>,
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
    instance: &engine_runtime::Instance,
    snapshot: &transaction::Snapshot,
    database: &str,
    relation: &str,
) -> Result<Option<String>, QueryError> {
    for (name, source) in instance
        .list_views(snapshot, database)
        .map_err(QueryError::storage)?
    {
        let parsed = parse(&source, sql_engine::CompileSettings::postgres())?;
        if projections(&parsed)?
            .iter()
            .any(|column| column.relation == relation.as_bytes())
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
        let record = access.record(0, item.relation)?;
        row.push(record.literal(item.literal, stored)?);
        columns.push(Column {
            id: slot as u64,
            name: item.name.to_vec(),
            visibility: ColumnVisibility::Visible,
            not_null_for_read: true,
            auto_increment: false,
            generated: false,
            ty: ColumnType {
                scalar: ScalarType::Domain(DomainType::Record),
                nullable: false,
                precision: 0,
                scale: 0,
                length: 0,
                length_in_characters: false,
                collation: 46,
            },
        });
    }
    Ok((columns, row))
}

impl Session {
    pub(super) fn create_view(
        &mut self,
        target: TableReference<'_>,
        projections: &[RecordProjection<'_>],
        source: &[u8],
    ) -> Result<(), QueryError> {
        self.with_schema_change(|session, tx| {
            let database = session.database.as_bytes();
            let name = table_name(database, target)?;
            let snapshot = session
                .instance
                .engine()
                .snapshot(Some(tx))
                .map_err(QueryError::Transaction)?;
            let access = Access {
                instance: &session.instance,
                snapshot,
                database: name.database.as_bytes(),
            };
            evaluate(&access, projections, false)?;
            session
                .instance
                .change_view(tx, name, Some(source))
                .map_err(|error| match error {
                    engine_runtime::Error::TableExists => {
                        QueryError::semantic("42P07", format!("relation {:?} already exists", name.table))
                    }
                    other => QueryError::storage(other),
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
            match session.instance.change_view(tx, name, None) {
                Ok(()) => Ok(()),
                Err(engine_runtime::Error::TableNotFound) if if_exists => Ok(()),
                Err(engine_runtime::Error::TableNotFound) => Err(QueryError::semantic(
                    "42P01",
                    format!("view {:?} does not exist", name.table),
                )),
                Err(error) => Err(QueryError::storage(error)),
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
            .find_view(&access.snapshot, name)
            .map_err(QueryError::storage)?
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
