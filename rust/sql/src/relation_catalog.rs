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
use crate::RowStore as Instance;
use crate::compiler::QuerySource;
use engine::Snapshot;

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
        .map_err(QueryError::catalog)?;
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
        let statement = crate::compiler::parse_statement(
            &catalog.table.definition,
            crate::compiler::StackBounds {
                low: 0,
                high: usize::MAX,
            },
            crate::compiler::CompileSettings::postgres(),
        )
        .map_err(|_| QueryError::InvalidRow)?;
        let crate::compiler::Statement::Ddl {
            command: crate::compiler::DdlStatement::CreateTable(create),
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
fn syntax(source: &[u8]) -> Option<parser::Parsed> {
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
}

fn fragment(source: &[u8], node: &parser::Node) -> Option<String> {
    let span = node.span();
    Some(
        std::str::from_utf8(source.get(span.start..span.end)?)
            .ok()?
            .trim()
            .to_owned(),
    )
}

pub(crate) fn table_elements(source: &[u8]) -> Option<Vec<String>> {
    let parsed = syntax(source)?;
    parsed
        .root()
        .create_table()?
        .elements
        .iter()
        .map(|element| fragment(source, element))
        .collect()
}

pub(crate) fn partition_overrides(source: &[u8]) -> Vec<String> {
    let Some(parsed) = syntax(source) else {
        return vec![];
    };
    let Some(part) = parsed.root().create_partition() else {
        return vec![];
    };
    part.overrides()
        .map(|(column, attrs)| {
            let mut text = String::from_utf8_lossy(column).into_owned();
            for attr in attrs {
                if let Some(value) = fragment(source, attr) {
                    text.push(' ');
                    text.push_str(&value);
                }
            }
            text
        })
        .collect()
}

pub(crate) fn partition_key(source: &[u8]) -> Option<(String, Vec<String>)> {
    let parsed = syntax(source)?;
    let child = parsed.root().create_partition();
    let key = if let Some(partition) = &child {
        partition.partition_key()?
    } else {
        parsed.root().create_table()?.partition?.partition()?
    };
    let strategy = match key.kind {
        parser::PartitionKind::List => "LIST",
        parser::PartitionKind::Range => "RANGE",
        parser::PartitionKind::Hash => "HASH",
        _ => return None,
    };
    let keys = key
        .key_expressions()
        .iter()
        .map(|term| {
            let (expression, opclass) = term.partition_term();
            let mut text = fragment(source, expression)?;
            if let Some(opclass) = opclass {
                text.push(' ');
                text.push_str(&fragment(source, opclass)?);
            }
            Some(text)
        })
        .collect::<Option<Vec<_>>>()?;
    Some((strategy.to_owned(), keys))
}

pub(crate) enum PartitionBound {
    Default,
    List(Vec<String>),
    Range(Vec<String>, Vec<String>),
    Hash(u64, u64),
}

pub(crate) fn partition_bound(source: &[u8]) -> Option<PartitionBound> {
    use parser::PartitionBoundSyntax;
    let parsed = syntax(source)?;
    let part = parsed.root().create_partition()?;
    let value = |node: &parser::Node| {
        if let Some((_, expr)) = crate::compiler::compile_index_expression(node, &[]) {
            match expr.evaluate(&[]).ok()? {
                row_data::Value::Signed(n) => return Some(n.to_string()),
                row_data::Value::Unsigned(n) => return Some(n.to_string()),
                _ => {}
            }
        }
        fragment(source, node)
    };
    let values = |nodes: &[parser::Node]| nodes.iter().map(value).collect::<Option<Vec<_>>>();
    Some(match part.bound {
        PartitionBoundSyntax::Default => PartitionBound::Default,
        PartitionBoundSyntax::Hash { modulus, remainder } => PartitionBound::Hash(modulus, remainder),
        PartitionBoundSyntax::List(items) => PartitionBound::List(values(items)?),
        PartitionBoundSyntax::Range(a, b) => PartitionBound::Range(
            vec![a.and_then(value).unwrap_or_else(|| "MINVALUE".into())],
            vec![b.and_then(value).unwrap_or_else(|| "MAXVALUE".into())],
        ),
        PartitionBoundSyntax::TupleRange(a, b) => PartitionBound::Range(values(a)?, values(b)?),
    })
}
