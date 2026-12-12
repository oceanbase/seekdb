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

use crate::{
    session::{QueryError, SettingsResult},
    settings_view,
};
use catalog_metadata::{Column, ColumnVisibility};
use engine_runtime::Instance;
use sql_engine::QuerySource;
use transaction::Snapshot;

#[derive(Clone)]
pub(crate) struct Relation {
    pub(crate) name: String,
    pub(crate) kind: char,
    pub(crate) persistence: char,
    pub(crate) partition: bool,
}

pub(crate) fn relations(
    instance: &Instance,
    snapshot: &Snapshot,
    database: &str,
) -> Result<Vec<Relation>, QueryError> {
    let tables = instance
        .list_tables(snapshot, database)
        .map_err(QueryError::storage)?;
    let mut relations = Vec::new();
    for catalog in tables {
        let parsed = parser::parse(
            &catalog.table.definition,
            parser::SqlMode::postgres(),
            parser::ParseMode::Sql,
            parser::StackBounds {
                low: 0,
                high: usize::MAX,
            },
        )
        .map_err(|_| QueryError::InvalidRow)?;
        let create = parsed.root().create_table().ok_or(QueryError::InvalidRow)?;
        let persistence = if create.temporary
            || create
                .name
                .database
                .is_some_and(|schema| schema.as_text().eq_ignore_ascii_case(b"pg_temp"))
        {
            't'
        } else if create.unlogged {
            'u'
        } else {
            'p'
        };
        let kind = if create.partition.is_some() { 'p' } else { 'r' };
        let partition = catalog.table.postgres_definition.as_ref().is_some_and(|source| {
            parser::parse(
                source,
                parser::SqlMode::postgres(),
                parser::ParseMode::Sql,
                parser::StackBounds {
                    low: 0,
                    high: usize::MAX,
                },
            )
            .ok()
            .is_some_and(|p| p.root().kind() == parser::NodeKind::CreatePartition)
        });
        relations.push(Relation {
            name: catalog.name.clone(),
            kind,
            persistence,
            partition,
        });
        let statement = sql_engine::parse_statement(
            &catalog.table.definition,
            sql_engine::StackBounds {
                low: 0,
                high: usize::MAX,
            },
            sql_engine::CompileSettings::postgres(),
        )
        .map_err(|_| QueryError::InvalidRow)?;
        let sql_engine::Statement::Ddl {
            command: sql_engine::DdlStatement::CreateTable(create),
            ..
        } = statement.classify::<()>().map_err(|_| QueryError::InvalidRow)?
        else {
            return Err(QueryError::InvalidRow);
        };
        let elements = create
            .bind_elements_for_storage::<()>(true)
            .map_err(|_| QueryError::InvalidRow)?;
        let columns = elements.columns;
        if columns.iter().any(|column| column.key_position != 0) {
            relations.push(Relation {
                name: format!("{}_pkey", catalog.name),
                kind: 'i',
                persistence,
                partition: false,
            });
        }
        for index in catalog.table.indexes {
            let name = String::from_utf8(index.name).map_err(|_| QueryError::InvalidRow)?;
            relations.push(Relation {
                name,
                kind: 'i',
                persistence,
                partition: false,
            });
        }
    }
    Ok(relations)
}

pub(crate) fn select(
    instance: &Instance,
    snapshot: &Snapshot,
    database: &str,
    query: QuerySource<'_>,
) -> Result<SettingsResult, QueryError> {
    let columns = ["relname", "relkind", "relpersistence"]
        .into_iter()
        .enumerate()
        .map(|(id, name)| Column {
            id: id as u64,
            name: name.as_bytes().to_vec(),
            visibility: ColumnVisibility::Visible,
            not_null_for_read: true,
            auto_increment: false,
            generated: false,
            ty: settings_view::text_type(false),
        })
        .collect();
    let rows = relations(instance, snapshot, database)?
        .into_iter()
        .map(|rel| {
            vec![
                settings_view::text(rel.name),
                settings_view::text(rel.kind.to_string()),
                settings_view::text(rel.persistence.to_string()),
            ]
        })
        .collect();
    settings_view::select_rows(
        database.as_bytes(),
        query,
        b"pg_catalog",
        b"pg_class",
        columns,
        rows,
    )
}
