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

//! Physical inner equijoin using a local secondary index and base-row lookups.

use std::sync::atomic::AtomicBool;

use physical_plan::{Projection, RowSelection};
use sql_executor::{IndexNestedLoop, Scan};
use sql_parser::{JoinKind, Node};
use sql_scalar::{Row, RowLayout, Value, ValueRef as ScalarRef};

use crate::catalog::{CatalogSnapshot, RelationLookup, TableName};
use crate::native_bridge::ffi::{NativePointColumn, NativeTextColumn, NativeTextResult};
use crate::native_catalog::{Access, Catalog, CatalogError, Session, Table};
use crate::native_connection::{disconnected, QUERY_INTERRUPTED};
use crate::native_program::Lowering;
use crate::native_query::{
    self, binding_column, binding_error, output_column, scalar_error, wire_type, BindingSnapshot,
    QueryError,
};
use crate::native_transaction::storage::RowRef;
use crate::native_transaction::{ExecutionError, IndexStorage, ReadStatement, Statement};
use crate::predicate::{Comparison, Predicate};
use crate::{
    Expression, ParameterFacts, ParameterLookup, ProjectionTemplate, QueryContext, RelationId,
    Source, ValueRef,
};

struct Snapshot<'a>([BindingSnapshot<'a>; 2]);

impl CatalogSnapshot for Snapshot<'_> {
    type Error = CatalogError;

    fn read_tables(&self, names: &[TableName<'_>]) -> Vec<Result<RelationLookup, CatalogError>> {
        let left = self.0[0].read_tables(names);
        let right = self.0[1].read_tables(names);
        left.into_iter()
            .zip(right)
            .map(|(left, right)| match left {
                Ok(RelationLookup::Missing) => right,
                found => found,
            })
            .collect()
    }
}

impl ParameterFacts for Snapshot<'_> {
    fn parameter(&self, _: usize) -> ParameterLookup {
        ParameterLookup::Missing
    }
    fn projection_template(&self, _: &Node) -> Option<ProjectionTemplate> {
        None
    }
}

struct Input {
    table: Table,
    alias: Vec<u8>,
    slots: Vec<u64>,
    columns: Vec<crate::catalog::Column>,
}

impl Input {
    fn bind(catalog: &mut Catalog<'_>, node: &Node) -> Result<Self, QueryError> {
        let source = node
            .as_named_query_table()
            .filter(|s| {
                s.index_hints.is_empty()
                    && s.snapshot.is_none()
                    && s.sampling.is_none()
                    && s.partitions.is_empty()
            })
            .ok_or(QueryError::Unsupported)?;
        let table = catalog.resolve(
            source.database.map(Node::as_text),
            source.name.as_text(),
            Access::Select,
        )?;
        catalog.require_base_storage(&table, true)?;
        let mut physical = catalog.columns(&table)?;
        physical.sort_by_key(|c| (c.key_position == 0, c.key_position, c.id));
        if physical.first().is_none_or(|c| c.key_position != 1) {
            return Err(QueryError::Unsupported);
        }
        let mut columns = physical
            .iter()
            .map(binding_column)
            .collect::<Result<Vec<_>, _>>()?;
        let slots = columns.iter().map(|c| c.id).collect();
        columns.sort_by_key(|c| c.id);
        Ok(Self {
            table,
            alias: source.alias.unwrap_or(source.name).as_text().to_vec(),
            slots,
            columns,
        })
    }
}

pub(crate) struct JoinPlan {
    outer: Table,
    inner: Table,
    outer_slot: usize,
    index: IndexStorage,
    project: Projection,
    fields: Vec<NativeTextColumn>,
    limit: u64,
}

pub(crate) fn bind(session: &Session, node: &Node, sql: &[u8]) -> Result<JoinPlan, QueryError> {
    let query = node
        .as_query()
        .filter(|q| q.has_only_projection_source_filter_limit() && q.hints().is_empty())
        .ok_or(QueryError::Unsupported)?;
    let limit = native_query::literal_limit(query)?;
    let [source] = query.sources() else {
        return Err(QueryError::Unsupported);
    };
    let join = source
        .as_joined_table()
        .filter(|j| matches!(j.kind, JoinKind::Inner | JoinKind::Straight))
        .ok_or(QueryError::Unsupported)?;
    let mut catalog = session.catalog()?;
    let mut inputs = [
        Input::bind(&mut catalog, join.left)?,
        Input::bind(&mut catalog, join.right)?,
    ];
    let [outer, inner] = &mut inputs;
    let snapshot = Snapshot([
        BindingSnapshot {
            table: &outer.table,
            columns: std::mem::take(&mut outer.columns),
        },
        BindingSnapshot {
            table: &inner.table,
            columns: std::mem::take(&mut inner.columns),
        },
    ]);
    let db = if join
        .right
        .as_named_query_table()
        .unwrap()
        .database
        .is_none()
    {
        inner.table.names().0
    } else {
        outer.table.names().0
    };
    let context = QueryContext {
        default_database: db,
        ..Default::default()
    };
    let bound = crate::bind_query(node, sql, context, &snapshot)
        .map_err(binding_error)?
        .ok_or(QueryError::Unsupported)?;
    let Some(Source::Join {
        conditions, keys, ..
    }) = bound
        .sources
        .nodes
        .iter()
        .find(|(id, _)| matches!(bound.sources.roots.as_slice(), [root] if root.0 == id.0))
        .map(|(_, source)| source)
    else {
        return Err(QueryError::Unsupported);
    };
    let [Predicate::Compare {
        operator: Comparison::Equal,
        left,
        right,
    }] = conditions.as_slice()
    else {
        return Err(QueryError::Unsupported);
    };
    if !keys.is_empty() {
        return Err(QueryError::Unsupported);
    }
    let (Expression::Column(ValueRef::Column(a)), Expression::Column(ValueRef::Column(b))) =
        (left, right)
    else {
        return Err(QueryError::Unsupported);
    };
    let (outer_key, inner_key) = if a.relation == RelationId(0) {
        (a, b)
    } else {
        (b, a)
    };
    if outer_key.relation != RelationId(0)
        || inner_key.relation != RelationId(1)
        || outer_key.ty.scalar != inner_key.ty.scalar
        || outer_key.ty.collation != inner_key.ty.collation
    {
        return Err(QueryError::Unsupported);
    }
    let outer_slot = outer
        .slots
        .iter()
        .position(|id| *id == outer_key.id)
        .ok_or(QueryError::Unsupported)?;
    let mut selected = None;
    for fact in catalog.indexes(&inner.table)? {
        if let Some(index) = Statement::index_storage(&catalog, fact, inner.slots[0])?
            .filter(|index| index.key_column == inner_key.id)
        {
            selected = Some(index);
            break;
        }
    }
    let index = selected.ok_or(QueryError::Unsupported)?;
    let mut lowering = Lowering::join(&outer.slots, &inner.slots);
    let filter = conditions
        .iter()
        .chain(&bound.filter)
        .map(|p| lowering.predicate(p))
        .collect::<Result<_, _>>()?;
    let mut projection = Vec::new();
    let mut columns = Vec::new();
    let mut fields = Vec::new();
    for item in bound.projection {
        let column = output_column(&item.expression)?;
        projection.push(lowering.expression(&item.expression)?);
        let (kind, size, is_unsigned) = wire_type(column.ty)?;
        let (database, table, original_table) = match &item.expression {
            Expression::Column(ValueRef::Column(c)) => {
                let input = if c.relation == RelationId(0) {
                    &*outer
                } else {
                    &*inner
                };
                let (db, name) = input.table.names();
                (db.to_vec(), input.alias.clone(), name.to_vec())
            }
            _ => (Vec::new(), Vec::new(), Vec::new()),
        };
        fields.push(NativeTextColumn {
            kind,
            is_unsigned,
            field: NativePointColumn {
                database,
                table,
                original_table,
                name: item.display_name.into_owned(),
                original_name: item.source_name.into_owned(),
                size,
                nullable: column.nullable,
            },
        });
        columns.push(column);
    }
    let project = Projection {
        expressions: lowering.finish()?,
        filter,
        projection,
        output: RowLayout::new(columns),
    };
    let [outer, inner] = inputs;
    Ok(JoinPlan {
        outer: outer.table,
        inner: inner.table,
        outer_slot,
        index,
        project,
        fields,
        limit,
    })
}

struct JoinedRow<'a> {
    layout: &'a RowLayout,
    outer: &'a [Value],
    inner: RowRef<'a>,
}

impl Row for JoinedRow<'_> {
    fn layout(&self) -> &RowLayout {
        self.layout
    }

    fn value(&self, slot: usize) -> Result<ScalarRef<'_>, sql_scalar::Error> {
        match self.outer.get(slot) {
            Some(value) => Ok(value.as_ref()),
            None => self.inner.value(slot - self.outer.len()),
        }
    }
}

impl JoinPlan {
    pub(crate) fn execute(
        self,
        statement: &mut Statement<'_, '_>,
        budget: usize,
        closed: Option<&AtomicBool>,
        out: &mut NativeTextResult,
    ) -> Result<(), ExecutionError> {
        let outer = statement.prepare_storage(&self.outer, Access::Select)?;
        let inner = statement.prepare_storage(&self.inner, Access::Select)?;
        if self.limit == 0 {
            out.columns = self.fields;
            return Ok(());
        }
        let joined = RowLayout::new(
            [outer.row_layout(), inner.row_layout()]
                .into_iter()
                .flat_map(|layout| (0..layout.len()).map(move |slot| *layout.column(slot).unwrap()))
                .collect(),
        );
        let read = ReadStatement::new(statement);
        let mut cursor = read.scan(&outer, RowSelection::Full)?;
        let check = || {
            if disconnected(closed) {
                Err(ExecutionError::Engine(QUERY_INTERRUPTED))
            } else {
                Ok(())
            }
        };
        let scan = Scan(|| {
            check()?;
            cursor
                .advance()?
                .map(|row| {
                    (0..row.layout().len())
                        .map(|slot| {
                            row.value(slot)
                                .map(ScalarRef::into_owned)
                                .map_err(scalar_error)
                        })
                        .collect::<Result<Vec<_>, _>>()
                })
                .transpose()
        });
        let remaining = std::cell::Cell::new(budget);
        let probe = |row: Vec<Value>| {
            let key = &row[self.outer_slot];
            if matches!(key, Value::Null) {
                return Ok(None);
            }
            let mut keys = read.index(&inner, &self.index, key)?;
            let (read, inner, joined, project, remaining) =
                (&read, &inner, &joined, &self.project, &remaining);
            Ok(Some(Scan(move || loop {
                check()?;
                let Some(entry) = keys.advance()? else {
                    return Ok(None);
                };
                let ScalarRef::Signed(pk) = entry.value(1).map_err(scalar_error)? else {
                    return Err(ExecutionError::InvalidHandle);
                };
                check()?;
                let mut point = read.scan(inner, RowSelection::PrimaryKey(pk))?;
                let Some(base) = point.advance()? else {
                    continue;
                };
                let pair = JoinedRow {
                    layout: joined,
                    outer: &row,
                    inner: base,
                };
                if native_query::matches_filter(&project.expressions, &project.filter, &pair)? {
                    let mut budget = remaining.get();
                    let encoded = native_query::encode_row(project, &pair, &mut budget)?;
                    remaining.set(budget);
                    return Ok(Some(encoded));
                }
            })))
        };
        native_query::drain(IndexNestedLoop::new(scan, probe), self.limit, out)?;
        out.columns = self.fields;
        Ok(())
    }
}
