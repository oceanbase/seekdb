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

//! Bind a text SELECT against one authorized catalog snapshot and select a physical plan.

use catalog_metadata::{Column, RelationLookup, TableName};
use sql_binding::catalog::CatalogSnapshot;
use sql_binding::{ParameterFacts, ParameterLookup, ProjectionTemplate, QueryContext, Source};
use sql_parser::{JoinKind, Node};

use crate::native_catalog::{name_matches, Access, Catalog, CatalogError, Session, Table};
use super::{join, single_table};
use super::{binding::{binding_column, binding_error}, output::TextEncoder, QueryError};

pub(crate) struct Plan {
    pub root: physical_plan::PhysicalQuery<Table, crate::native_transaction::IndexStorage>,
    pub fields: Vec<crate::native_bridge::ffi::NativeTextColumn>,
}

impl Plan {
    pub(crate) fn execute(
        self,
        statement: &mut crate::native_transaction::Statement<'_, '_>,
        budget: usize,
        closed: Option<&std::sync::atomic::AtomicBool>,
        mut emit: impl FnMut(&[crate::native_bridge::ffi::NativeTextColumn],
            Vec<crate::native_bridge::ffi::NativeTextRow>) -> Result<(), crate::native_transaction::ExecutionError>,
    ) -> Result<Vec<crate::native_bridge::ffi::NativeTextColumn>, crate::native_transaction::ExecutionError> {
        use crate::native_bridge::ffi::{NativeTextCell, NativeTextRow};
        let mut reader = crate::native_transaction::ReadStatement::new(statement, closed);
        let row_upper_bound = self.fields.iter().fold(std::mem::size_of::<NativeTextRow>(), |bytes, field| {
            bytes.saturating_add(std::mem::size_of::<NativeTextCell>())
                .saturating_add((field.field.size as usize).max(22))
        });
        let max_rows = (budget / row_upper_bound).clamp(1, 64);
        sql_executor::execute(
            self.root,
            &mut reader,
            &mut TextEncoder(budget),
            std::num::NonZeroUsize::new(max_rows).unwrap(),
            |rows| emit(&self.fields, rows),
        )?;
        Ok(self.fields)
    }
}

pub(crate) struct Input {
    pub table: Table,
    pub alias: Vec<u8>,
    pub slots: Vec<u64>,
    pub key_id: Option<u64>,
    columns: Vec<Column>,
    pub ann_indexes: Vec<sql_optimizer::AnnIndex>,
    pub(crate) ordinary_columns: bool,
    pub(crate) fulltext_columns: bool,
}

impl Input {
    fn resolve(
        catalog: &mut Catalog<'_>,
        source: &sql_parser::query::NamedTable<'_>,
    ) -> Result<Self, QueryError> {
        if source.snapshot.is_some() || source.sampling.is_some() || !source.partitions.is_empty() {
            return Err(QueryError::Unsupported);
        }
        let table = catalog.resolve(
            source.database.map(Node::as_text),
            source.name.as_text(),
            Access::Select,
        )?;
        let mut physical = catalog.columns(&table)?;
        let ann_indexes = if physical.iter().any(|column| {
            column.visible && column.data_type == crate::native_bridge::ffi::NativeColumnType::Other
        }) {
            catalog.ann_indexes(&table)?
        } else {
            Vec::new()
        };
        physical.sort_by_key(|c| (c.key_position == 0, c.key_position, c.id));
        let key_id = physical
            .first()
            .filter(|c| c.key_position == 1)
            .map(|c| c.id as u64);
        let mut columns = Vec::with_capacity(physical.len());
        let mut ordinary_columns = true;
        let mut fulltext_columns = true;
        for column in &physical {
            let bound = match binding_column(column) {
                Ok(bound) => bound,
                Err(QueryError::Unsupported) => {
                    ordinary_columns = false;
                    fulltext_columns &= !column.visible;
                    let vector = ann_indexes.iter()
                        .find(|index| Some(index.column) == u64::try_from(column.id).ok());
                    match vector {
                        Some(index) => super::binding::binding_vector_column(column, index.dimension)?,
                        None => super::binding::binding_typed_column(column, sql_types::column::ScalarType::Untyped)?,
                    }
                }
                Err(error) => return Err(error),
            };
            columns.push(bound);
        }
        let slots = columns.iter().map(|c| c.id).collect();
        columns.sort_by_key(|c| c.id);
        Ok(Self {
            table,
            alias: source.alias.unwrap_or(source.name).as_text().to_vec(),
            slots,
            key_id,
            columns,
            ann_indexes,
            ordinary_columns,
            fulltext_columns,
        })
    }
}

struct Snapshot(Vec<Input>);

impl CatalogSnapshot for Snapshot {
    type Error = CatalogError;

    fn read_tables(&self, names: &[TableName<'_>]) -> Vec<Result<RelationLookup, CatalogError>> {
        names
            .iter()
            .map(|name| {
                let found = self.0.iter().find(|input| {
                    let (db, table) = input.table.names();
                    name_matches(false, db, name.database) && name_matches(false, table, name.name)
                });
                Ok(found.map_or(RelationLookup::Missing, |input| {
                    RelationLookup::Table(catalog_metadata::Table {
                        id: input.table.id(),
                        version: input.table.version(),
                        has_triggers: false,
                        columns: input.columns.clone(),
                    })
                }))
            })
            .collect()
    }
}

impl ParameterFacts for Snapshot {
    fn parameter(&self, _: usize) -> ParameterLookup {
        ParameterLookup::Missing
    }
    fn projection_template(&self, _: &Node) -> Option<ProjectionTemplate> {
        None
    }
}

pub(crate) fn prepare(session: &Session, node: &Node, sql: &[u8]) -> Result<Plan, QueryError> {
    let query = node.as_query().ok_or(QueryError::Unsupported)?;
    let parallel = sql_binding::native_read_parallel(query).ok_or(QueryError::Unsupported)?;
    let [source] = query.sources() else {
        return Err(QueryError::Unsupported);
    };
    let mut catalog = session.catalog()?;
    let mut inputs = Vec::new();
    let mut index_hints = &[][..];
    if let Some(join) = source.as_joined_table() {
        if parallel || !matches!(join.kind, JoinKind::Inner | JoinKind::Straight) {
            return Err(QueryError::Unsupported);
        }
        for node in [join.left, join.right] {
            let source = node
                .as_named_query_table()
                .filter(|s| s.index_hints.is_empty())
                .ok_or(QueryError::Unsupported)?;
            let input = Input::resolve(&mut catalog, &source)?;
            if input.key_id.is_none() || !input.ordinary_columns {
                return Err(QueryError::Unsupported);
            }
            inputs.push(input);
        }
    } else {
        let source = source
            .as_named_query_table()
            .ok_or(QueryError::Unsupported)?;
        index_hints = source.index_hints;
        inputs.push(Input::resolve(&mut catalog, &source)?);
    }
    let snapshot = Snapshot(inputs);
    let context = QueryContext::for_session(session.database_name(), parallel);
    let bound = sql_binding::bind_logical_query(node, sql, context, &snapshot)
        .map_err(binding_error)?
        .ok_or(QueryError::Unsupported)?;
    match bound.sources.single_root() {
        Some(Source::Table(_)) => {
            let [input]: [Input; 1] = snapshot.0.try_into().map_err(|_| QueryError::Unsupported)?;
            single_table::plan(&mut catalog, input, index_hints, bound, parallel)
        }
        Some(Source::Join { .. }) => {
            let pair: [Input; 2] = snapshot.0.try_into().map_err(|_| QueryError::Unsupported)?;
            for input in &pair {
                catalog.require_base_storage(&input.table, true)?;
            }
            join::plan(&mut catalog, pair, bound)
        }
        None => Err(QueryError::Unsupported),
    }
}
