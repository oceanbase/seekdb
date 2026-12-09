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

use std::{marker::PhantomData, num::NonZeroUsize};

use binding::QueryContext;
use catalog_metadata::{name_matches, Table};
use executor::StatementReader;
use bound_statement::{BoundExpr, BoundQuery, RelationId, Source, ValueRef};
use catalog_metadata::{AnnIndex, FulltextIndex};
use planner::{IndexPolicy, TableIndexes};
use parser::{query::{index_hint_kind, index_hint_names, NamedTable}, IndexHintKind, JoinKind, Node};
use physical_plan::{KeyAccess, PhysicalNode, PhysicalQuery, TableAccess};
use row_data::{ColumnDesc, RowEncoder, RowLayout, Value};

use crate::{catalog::Snapshot, QueryError, QuerySource, TableReference};

/// Access to tables and indexes authorized for this statement.
pub trait ReadCatalog {
    type Table;
    type Index;
    type Error;

    fn resolve(&mut self, source: TableReference<'_>) -> Result<ReadTable<Self::Table>, QueryError<Self::Error>>;
    fn require_base_storage(&mut self, table: &Self::Table) -> Result<(), Self::Error>;
    fn fulltext_indexes(&mut self, table: &Self::Table) -> Result<Vec<FulltextIndex>, Self::Error>;
    fn find_index<V>(
        &mut self, table: &Self::Table, primary: u64,
        allowed: impl Fn(&[u8]) -> bool,
        match_column: impl FnMut(u64) -> Option<V>,
    ) -> Result<Option<(Self::Index, V)>, Self::Error>;
}

/// Resolved table and the snapshot offered to the binder.
pub struct ReadTable<T> {
    pub handle: T,
    pub database: Vec<u8>,
    pub name: Vec<u8>,
    pub columns: Table,
    pub slots: Vec<u64>,
    pub primary_key: Option<u64>,
    pub ann_indexes: Vec<AnnIndex>,
    pub ordinary_columns: bool,
    pub fulltext_columns: bool,
}

struct Input<T> {
    table: ReadTable<T>,
    alias: Vec<u8>,
}

pub struct SelectColumn {
    pub descriptor: ColumnDesc,
    pub database: Vec<u8>,
    pub table: Vec<u8>,
    pub original_table: Vec<u8>,
    pub name: Vec<u8>,
    pub original_name: Vec<u8>,
}

pub struct SelectPlan<T, I, C = SelectColumn> {
    pub root: PhysicalQuery<T, I>,
    pub columns: Vec<C>,
}

impl<T, I> SelectPlan<T, I> {
    /// Execute with typed values, leaving result formatting to the caller.
    pub fn execute<R>(
        self, reader: &mut R, max_rows: NonZeroUsize,
        emit: impl FnMut(&[SelectColumn], Vec<Vec<Value>>) -> Result<(), R::Error>,
    ) -> Result<Vec<SelectColumn>, R::Error>
    where
        R: StatementReader<Table = T, Index = I>,
    {
        self.execute_encoded(reader, &mut TypedRows(PhantomData), max_rows, emit)
    }

    /// Run a compiled read with typed parameters and consume typed output batches.
    pub fn execute_bound<R>(
        &self, parameters: &[Value], reader: &mut R, max_rows: NonZeroUsize,
        emit: impl FnMut(&[SelectColumn], Vec<Vec<Value>>) -> Result<(), R::Error>,
    ) -> Result<(), R::Error>
    where
        R: StatementReader<Table = T, Index = I>,
    {
        self.execute_with_parameters(parameters, reader, &mut TypedRows(PhantomData), max_rows, emit)
    }

}

pub struct SelectExplanation<'a, T> {
    pub table: &'a T,
    pub access: &'static [u8],
    pub key: Option<&'a [u8]>,
}

impl<T, I, C> SelectPlan<T, I, C> {
    pub fn parameter_types(&self, count: usize) -> Vec<Option<sql_types::SqlType>> {
        (0..count).map(|slot| self.root.parameter_types.get(&slot).copied()).collect()
    }

    pub fn explain<'a>(
        &'a self, index_name: impl FnOnce(&'a I) -> &'a [u8],
    ) -> Option<SelectExplanation<'a, T>> {
        let mut node = &self.root.root;
        while let Some(input) = node.unary_input() {
            node = input;
        }
        let PhysicalNode::Scan { table, access } = node else { return None };
        let (access, key) = match access {
            TableAccess::Fulltext(search) => (&b"FULLTEXT INDEX SEARCH"[..], Some(search.index_name.as_slice())),
            TableAccess::Ann(search) => (&b"HNSW INDEX SEARCH"[..], Some(search.index_name.as_slice())),
            TableAccess::ParallelScan => (&b"PARALLEL TABLE SCAN"[..], None),
            TableAccess::Base(KeyAccess::Point(_)) => (&b"PRIMARY KEY LOOKUP"[..], Some(b"PRIMARY".as_slice())),
            TableAccess::Base(KeyAccess::Range { .. }) => (&b"PRIMARY KEY RANGE SCAN"[..], Some(b"PRIMARY".as_slice())),
            TableAccess::Base(KeyAccess::Full) => (&b"TABLE SCAN"[..], None),
            TableAccess::Index { storage, .. } => (&b"SECONDARY INDEX LOOKUP"[..], Some(index_name(storage))),
        };
        Some(SelectExplanation { table, access, key })
    }


    pub fn map_columns<M, E>(
        self, map: impl FnMut(C) -> Result<M, E>,
    ) -> Result<SelectPlan<T, I, M>, E> {
        Ok(SelectPlan { root: self.root, columns: self.columns.into_iter().map(map).collect::<Result<_, _>>()? })
    }

    /// Project results with a consumer-supplied encoder while source rows are borrowed.
    pub fn execute_encoded<R, E>(
        self, reader: &mut R, encoder: &mut E, max_rows: NonZeroUsize,
        mut emit: impl FnMut(&[C], Vec<E::Output>) -> Result<(), R::Error>,
    ) -> Result<Vec<C>, R::Error>
    where
        R: StatementReader<Table = T, Index = I>,
        E: RowEncoder<Error = R::Error>,
    {
        self.execute_with_parameters(&[], reader, encoder, max_rows, &mut emit)?;
        Ok(self.columns)
    }

    pub fn execute_with_parameters<R, E>(
        &self, parameters: &[Value], reader: &mut R, encoder: &mut E, max_rows: NonZeroUsize,
        mut emit: impl FnMut(&[C], Vec<E::Output>) -> Result<(), R::Error>,
    ) -> Result<(), R::Error>
    where
        R: StatementReader<Table = T, Index = I>,
        E: RowEncoder<Error = R::Error>,
    {
        executor::execute(&self.root, parameters, reader, encoder, max_rows, |rows| emit(&self.columns, rows))
    }
}

struct TypedRows<E>(PhantomData<fn() -> E>);

impl<E> RowEncoder for TypedRows<E> {
    type Output = Vec<Value>;
    type Error = E;

    fn encode(
        &mut self, _: &RowLayout, values: impl Iterator<Item = Result<Value, E>>,
    ) -> Result<Self::Output, E> {
        values.collect()
    }
}

/// Admit the SQL clauses implemented by the native read pipeline.
fn native_read_parallel(query: parser::query::Query<'_>) -> Option<bool> {
    let parallel = match query.hints() {
        [] => false,
        [hint] if hint.explicit_parallel_hint_degree() == Some(2) => true,
        _ => return None,
    };
    let limit = match query.limit() {
        None => None,
        Some(limit) if limit.offset.is_none() => Some(limit.count.literal()
            .filter(|value| matches!(value.kind, parser::LiteralKind::Integer | parser::LiteralKind::Unsigned))?
            .integer),
        _ => return None,
    };
    if query.is_approximate() && (parallel || !limit.is_some_and(|count| count <= u64::from(u32::MAX))) {
        return None;
    }
    Some(parallel)
}

/// Bind and plan a SELECT against the caller's authorized catalog.
pub fn prepare_select<C: ReadCatalog>(
    database: &[u8], query: QuerySource<'_>, parameters: bool,
    catalog: impl FnOnce() -> Result<C, C::Error>,
) -> Result<SelectPlan<C::Table, C::Index>, QueryError<C::Error>> {
    let QuerySource { node, source: sql } = query;
    let query = node.as_query().ok_or(QueryError::Unsupported)?;
    let parallel = native_read_parallel(query).ok_or(QueryError::Unsupported)?;
    let mut catalog = catalog().map_err(QueryError::Catalog)?;
    let mut inputs = Vec::new();
    let mut index_hints = &[][..];
    match query.sources() {
        [] if !parallel => {}
        [source] => {
            if let Some(join) = source.as_joined_table() {
                if parallel || !matches!(join.kind, JoinKind::Inner | JoinKind::Straight) {
                    return Err(QueryError::Unsupported);
                }
                for node in [join.left, join.right] {
                    let source = node.as_named_query_table().filter(|s| s.index_hints.is_empty())
                        .ok_or(QueryError::Unsupported)?;
                    let input = resolve(&mut catalog, &source)?;
                    if input.table.primary_key.is_none() || !input.table.ordinary_columns {
                        return Err(QueryError::Unsupported);
                    }
                    inputs.push(input);
                }
            } else {
                let source = source.as_named_query_table().ok_or(QueryError::Unsupported)?;
                index_hints = source.index_hints;
                inputs.push(resolve(&mut catalog, &source)?);
            }
        }
        _ => return Err(QueryError::Unsupported),
    }

    let context = QueryContext::for_session(database, parallel);
    let snapshot = Snapshot::<_, C::Error>::new(inputs.iter().map(|input| {
        let table = &input.table;
        (table.database.as_slice(), table.name.as_slice(), &table.columns)
    }), parameters);
    let bound = binding::bind_native_read(node, sql, context, &snapshot)?
        .ok_or(QueryError::Unsupported)?;
    match bound.sources.single_root() {
        Some(Source::Table(_)) => {
            let [input] = inputs.try_into().map_err(|_| QueryError::Unsupported)?;
            plan_table(&mut catalog, input, index_hints, bound, parallel)
        }
        Some(Source::Join { .. }) => {
            let pair: [Input<C::Table>; 2] = inputs.try_into().map_err(|_| QueryError::Unsupported)?;
            for input in &pair {
                catalog.require_base_storage(&input.table.handle).map_err(QueryError::Catalog)?;
            }
            plan_join(&mut catalog, pair, bound)
        }
        None if inputs.is_empty() => make_plan(planner::plan_singleton::<_, _, QueryError<C::Error>>(bound)?, |_| None),
        None => Err(QueryError::Unsupported),
    }
}

fn resolve<C: ReadCatalog>(
    catalog: &mut C, source: &NamedTable<'_>,
) -> Result<Input<C::Table>, QueryError<C::Error>> {
    if source.snapshot.is_some() || source.sampling.is_some() || !source.partitions.is_empty() {
        return Err(QueryError::Unsupported);
    }
    let table = catalog.resolve(source.into())?;
    let alias = source.alias.unwrap_or(source.name).as_text().to_vec();
    Ok(Input { table, alias })
}

struct AuthorizedIndexes<'a, C: ReadCatalog, F> {
    catalog: &'a mut C,
    ann_indexes: Vec<AnnIndex>,
    ordinary_columns: bool,
    fulltext_columns: bool,
    allowed: F,
}

impl<C: ReadCatalog, F: Fn(&[u8]) -> bool> TableIndexes for AuthorizedIndexes<'_, C, F> {
    type Table = C::Table;
    type Storage = C::Index;
    type Error = QueryError<C::Error>;

    fn ann(&mut self) -> Result<Vec<AnnIndex>, Self::Error> {
        Ok(std::mem::take(&mut self.ann_indexes))
    }

    fn fulltext(&mut self, table: &Self::Table) -> Result<Vec<FulltextIndex>, Self::Error> {
        if !self.fulltext_columns {
            return Err(QueryError::Unsupported);
        }
        self.catalog.fulltext_indexes(table).map_err(QueryError::Catalog)
    }

    fn ordinary(&mut self, table: &Self::Table) -> Result<(), Self::Error> {
        if !self.ordinary_columns {
            return Err(QueryError::Unsupported);
        }
        self.catalog.require_base_storage(table).map_err(QueryError::Catalog)
    }

    fn secondary(
        &mut self, table: &Self::Table, primary: u64, match_column: impl FnMut(u64) -> Option<Value>,
    ) -> Result<Option<(Self::Storage, Value)>, Self::Error> {
        self.catalog.find_index(table, primary, &self.allowed, match_column).map_err(QueryError::Catalog)
    }
}

fn plan_table<C: ReadCatalog>(
    catalog: &mut C, input: Input<C::Table>, index_hints: &[Node], bound: BoundQuery<'_>, parallel: bool,
) -> Result<SelectPlan<C::Table, C::Index>, QueryError<C::Error>> {
    let Input { table, alias } = input;
    let hint = match index_hints {
        [] => None,
        [hint] => Some((index_hint_kind(hint), index_hint_names(hint))),
        _ => return Err(QueryError::Unsupported),
    };
    let allowed = |name: &[u8]| {
        hint.is_none_or(|(kind, names)| {
            let listed = names.iter().any(|candidate| name_matches(false, candidate.as_text(), name));
            if kind == IndexHintKind::Ignore { !listed } else { listed }
        })
    };
    let policy = match hint {
        None => IndexPolicy::Automatic,
        Some((IndexHintKind::Force, _)) => IndexPolicy::ForceIndex,
        _ if allowed(b"PRIMARY") => IndexPolicy::AllowPrimary,
        _ => IndexPolicy::ExcludePrimary,
    };
    let generated = planner::plan_table(
        bound, (table.handle, &table.slots), table.primary_key, policy, parallel, &mut AuthorizedIndexes {
            catalog, ann_indexes: table.ann_indexes, ordinary_columns: table.ordinary_columns,
            fulltext_columns: table.fulltext_columns, allowed,
        },
    )?;
    let origin = (table.database, alias, table.name);
    make_plan(generated, |_| Some(&origin))
}

fn plan_join<C: ReadCatalog>(
    catalog: &mut C, [outer, inner]: [Input<C::Table>; 2], bound: BoundQuery<'_>,
) -> Result<SelectPlan<C::Table, C::Index>, QueryError<C::Error>> {
    let origins = [
        (outer.table.database, outer.alias, outer.table.name),
        (inner.table.database, inner.alias, inner.table.name),
    ];
    let generated = planner::plan_join(
        bound,
        [(outer.table.handle, &outer.table.slots), (inner.table.handle, &inner.table.slots)],
        inner.table.primary_key.ok_or(QueryError::Unsupported)?,
        |table, primary, column| {
            catalog.find_index(table, primary, |_| true, |key| (key == column).then_some(()))
                .map(|found| found.map(|(index, ())| index))
                .map_err(QueryError::Catalog)
        },
    )?;
    make_plan(generated, |expr| match expr {
        BoundExpr::Column(ValueRef::Column(column)) => {
            Some(&origins[usize::from(column.relation != RelationId(0))])
        }
        _ => None,
    })
}

type ColumnOrigin = (Vec<u8>, Vec<u8>, Vec<u8>);

fn make_plan<'a, T, I, E>(
    planner::GeneratedQuery { root, projection }: planner::GeneratedQuery<'_, T, I>,
    origin: impl Fn(&BoundExpr) -> Option<&'a ColumnOrigin>,
) -> Result<SelectPlan<T, I>, QueryError<E>> {
    let columns = projection.into_iter().enumerate().map(|(slot, item)| {
        let descriptor = root.output.column(slot).ok_or(QueryError::<E>::Unsupported)?;
        let (database, table, original_table) = origin(&item.expression).cloned().unwrap_or_default();
        Ok(SelectColumn {
            descriptor: *descriptor, database, table, original_table,
            name: item.display_name.into_owned(), original_name: item.source_name.into_owned(),
        })
    }).collect::<Result<_, QueryError<E>>>()?;
    Ok(SelectPlan { root, columns })
}
