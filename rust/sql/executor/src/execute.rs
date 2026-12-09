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

//! Instantiation of resolved physical plans on one statement snapshot.

use std::num::NonZeroUsize;
use std::ops::RangeInclusive;
use std::sync::{atomic::Ordering, Arc};

use physical_plan::{
    AnnSearch, FulltextSearch, IndexNestedLoopJoin, PhysicalNode, PhysicalQuery, Projection, RowSelection,
    TableAccess,
};
use row_data::{OwnedRow, Row, RowLayout, Truth, Value, ValueRef};

use crate::retrieval::{AnnScan, CandidateLookup, FulltextScan, FulltextSource};
use crate::operators::{Aggregate, Distinct, Sort};
use scalar::PhysicalExpr;
use crate::{with_partitions, BatchSource, FilterProject, IndexNestedLoop, Limit, Scan};

/// Advancing invalidates values borrowed from the preceding row.
pub trait Cursor {
    type Error;
    fn advance(&mut self) -> Result<Option<impl Row + '_>, Self::Error>;
}

/// A worker opens, uses and drops its own cursor on the captured snapshot.
pub trait PartitionReader: Sync {
    type Error;
    fn open(
        &self,
        keys: RangeInclusive<i64>,
    ) -> Result<impl Cursor<Error = Self::Error> + '_, Self::Error>;
}

pub trait StatementReader {
    type Table;
    type Storage;
    type Index;
    type Cursor<'a>: Cursor<Error = Self::Error>
    where
        Self: 'a;
    type Error: From<scalar::Error> + Clone + Send;
    const INVALID_ROW: Self::Error;
    const WORKER_UNAVAILABLE: Self::Error;

    fn check(&self) -> Result<(), Self::Error> { Ok(()) }

    fn prepare(&self, table: &Self::Table) -> Result<Self::Storage, Self::Error>;
    fn layout(storage: &Self::Storage) -> &RowLayout;
    fn scan<'a>(
        &'a self,
        table: &'a Self::Storage,
        selection: RowSelection,
    ) -> Result<Self::Cursor<'a>, Self::Error>;
    fn lookup<'a>(
        &'a self,
        table: &'a Self::Storage,
        index: &'a Self::Index,
        key: &Value,
    ) -> Result<Self::Cursor<'a>, Self::Error>;
    fn ann<'a>(
        &'a self,
        table: &'a Self::Table,
        search: &'a AnnSearch,
        count: u64,
    ) -> Result<(Vec<u64>, impl CandidateLookup<Error = Self::Error> + 'a), Self::Error>;
    fn fulltext<'a>(
        &'a self, table: &'a Self::Table, search: &'a FulltextSearch,
    ) -> Result<impl FulltextSource<Error = Self::Error> + 'a, Self::Error>;
    fn snapshot<'a>(
        &'a self,
        table: &'a Self::Storage,
    ) -> Result<impl PartitionReader<Error = Self::Error> + 'a, Self::Error>;
}

enum RowValues<'a> {
    Borrowed {
        width: usize,
        get: &'a dyn Fn(usize) -> Result<Value, scalar::Error>,
    },
    Owned(Vec<Value>),
}

impl RowValues<'_> {
    fn get(&self, slot: usize) -> Result<Value, scalar::Error> {
        match self {
            Self::Borrowed { get, .. } => get(slot),
            Self::Owned(values) => values.get(slot).cloned().ok_or(scalar::Error::MissingInput),
        }
    }

    fn into_values(self, count: usize) -> Result<Vec<Value>, scalar::Error> {
        match self {
            Self::Borrowed { width, get } if count <= width => (0..count).map(get).collect(),
            Self::Owned(mut values) if count <= values.len() => {
                values.truncate(count);
                Ok(values)
            }
            _ => Err(scalar::Error::InvalidRow),
        }
    }

    fn width(&self) -> usize {
        match self {
            Self::Borrowed { width, .. } => *width,
            Self::Owned(values) => values.len(),
        }
    }
}

enum RowStep<'a> {
    Filter(&'a [Arc<PhysicalExpr>]),
    Projection(&'a Projection, usize),
}

/// Adjacent row operators evaluate from the leaf toward the root. With a
/// storage cursor the first step reads slots directly from its borrowed row.
#[derive(Default)]
struct RowPipeline<'a> {
    steps: Vec<RowStep<'a>>,
    parameters: &'a [Value],
}

impl RowPipeline<'_> {
    fn evaluate(&self, mut row: RowValues<'_>) -> Result<Option<Vec<Value>>, scalar::Error> {
        for step in self.steps.iter().rev() {
            match step {
                RowStep::Filter(predicates) => {
                    for predicate in *predicates {
                        if predicate.evaluate_with_input(|slot| row.get(slot), self.parameters)?.truth()? != Truth::True {
                            return Ok(None);
                        }
                    }
                }
                RowStep::Projection(Projection::Expressions(expressions), _) => {
                    let values = expressions.iter()
                        .map(|expr| expr.evaluate_with_input(|slot| row.get(slot), self.parameters))
                        .collect::<Result<_, _>>()?;
                    row = RowValues::Owned(values);
                }
                RowStep::Projection(Projection::Prefix, width) => {
                    row = RowValues::Owned(row.into_values(*width)?);
                }
            }
        }
        let width = row.width();
        row.into_values(width).map(Some)
    }

    fn borrowed(&self, row: &dyn Row) -> Result<Option<Vec<Value>>, scalar::Error> {
        self.evaluate(RowValues::Borrowed {
            width: row.layout().len(),
            get: &|slot| Ok(row.value(slot)?.into_owned()),
        })
    }

    fn batches<E: From<scalar::Error>>(
        &self,
        input: &mut Rows<'_, E>,
        run: &mut Run<'_, E>,
    ) -> Result<(), E> {
        if self.steps.is_empty() {
            return run(input);
        }
        run(&mut FilterProject {
            input,
            evaluate: |row| self.evaluate(RowValues::Owned(row)).map_err(E::from),
        })
    }
}

type Rows<'a, E> = dyn BatchSource<Row = Vec<Value>, Error = E> + 'a;
type Run<'a, E> = dyn FnMut(&mut Rows<'_, E>) -> Result<(), E> + 'a;

/// Preserve index and base cursor lifetimes while passing each borrowed base row to its consumer.
fn index_rows<'a, R: StatementReader>(
    reader: &'a R,
    table: &'a R::Storage,
    index: &'a R::Index,
    key: &Value,
    mut consume: impl FnMut(&dyn Row) -> Result<Option<Vec<Value>>, R::Error> + 'a,
) -> Result<impl BatchSource<Row = Vec<Value>, Error = R::Error> + 'a, R::Error> {
    let mut keys = reader.lookup(table, index, key)?;
    Ok(Scan(move || loop {
        let Some(entry) = keys.advance()? else {
            return Ok(None);
        };
        let ValueRef::Signed(key) = entry.value(1).map_err(scalar::Error::from)? else {
            return Err(R::INVALID_ROW);
        };
        let mut point = reader.scan(table, RowSelection::PrimaryKey(key))?;
        let row = point.advance()?;
        if let Some(row) = row {
            if let Some(output) = consume(&row)? {
                return Ok(Some(output));
            }
        }
    }))
}

/// Pullable rows and their output layout. The stream borrows the execution
/// state, including its cursors, for the duration of the consumer callback.
pub struct QueryBatches<'a, E> {
    layout: &'a RowLayout,
    root: &'a mut Rows<'a, E>,
}

impl<E> QueryBatches<'_, E> {
    pub fn layout(&self) -> &RowLayout {
        self.layout
    }

    pub fn next_batch(&mut self, max_rows: NonZeroUsize) -> Result<Option<Vec<Vec<Value>>>, E> {
        self.root.next_batch(max_rows)
    }
}

/// Instantiate a read on a live statement. Returning from the callback,
/// including on error or before EOF, releases its cursors and joins workers.
pub fn execute<R: StatementReader>(
    plan: &PhysicalQuery<R::Table, R::Index>,
    parameters: &[Value],
    reader: &R,
    mut consume: impl FnMut(QueryBatches<'_, R::Error>) -> Result<(), R::Error>,
) -> Result<(), R::Error> {
    instantiate(&plan.root, parameters, reader, &mut |root| {
        consume(QueryBatches { layout: &plan.output, root: &mut &mut *root })
    })
}

fn instantiate<R: StatementReader>(
    mut node: &PhysicalNode<R::Table, R::Index>,
    parameters: &[Value],
    reader: &R,
    run: &mut Run<'_, R::Error>,
) -> Result<(), R::Error> {
    let mut pipeline = RowPipeline { steps: Vec::new(), parameters };
    let check = || reader.check();
    loop {
        match node {
            PhysicalNode::Filter { input, predicates } => {
                pipeline.steps.push(RowStep::Filter(predicates));
                node = input;
            }
            PhysicalNode::Projection { input, expressions, output } => {
                pipeline.steps.push(RowStep::Projection(expressions, output.len()));
                node = input;
            }
            PhysicalNode::OneRow => {
                let mut pending = true;
                return run(&mut Scan(|| {
                    if !std::mem::take(&mut pending) {
                        return Ok(None);
                    }
                    Ok(pipeline.evaluate(RowValues::Owned(Vec::new()))?)
                }));
            }
            PhysicalNode::Scan { table, access } => {
                return scan(table, access, &pipeline, reader, run);
            }
            PhysicalNode::IndexNestedLoopJoin(join) => {
                return join_rows(join, &pipeline, reader, run);
            }
            PhysicalNode::Sort { input, keys } => {
                return instantiate(input, parameters, reader, &mut |child| {
                    pipeline.batches(&mut Sort::new(child, keys, &check), run)
                });
            }
            PhysicalNode::Distinct { input, keys } => {
                return instantiate(input, parameters, reader, &mut |child| {
                    pipeline.batches(&mut Distinct::new(child, keys), run)
                });
            }
            PhysicalNode::Aggregate { input, sums } => {
                return instantiate(input, parameters, reader, &mut |child| {
                    pipeline.batches(&mut Aggregate::new(child, sums, &check), run)
                });
            }
            PhysicalNode::Limit { input, count: 0 } => {
                validate_tables(input, reader)?;
                return run(&mut Scan(|| Ok(None)));
            }
            PhysicalNode::Limit { input, count } => {
                return instantiate(input, parameters, reader, &mut |child| {
                    pipeline.batches(&mut Limit::new(child, *count), run)
                });
            }
        }
    }
}

// LIMIT 0 preserves table validation without opening a cursor or a worker.
fn validate_tables<R: StatementReader>(
    mut node: &PhysicalNode<R::Table, R::Index>, reader: &R,
) -> Result<(), R::Error> {
    while let Some(input) = node.unary_input() {
        node = input;
    }
    match node {
        PhysicalNode::Scan { access: TableAccess::Ann(_) | TableAccess::Fulltext(_), .. }
        | PhysicalNode::OneRow => {}
        PhysicalNode::Scan { table, .. } => {
            reader.prepare(table)?;
        }
        PhysicalNode::IndexNestedLoopJoin(join) => {
            validate_tables(&join.outer, reader)?;
            reader.prepare(&join.inner.table)?;
        }
        _ => unreachable!("unary inputs have been traversed"),
    }
    Ok(())
}

fn scan<R: StatementReader>(
    table: &R::Table,
    access: &TableAccess<R::Index>,
    pipeline: &RowPipeline<'_>,
    reader: &R,
    run: &mut Run<'_, R::Error>,
) -> Result<(), R::Error> {
    let storage;
    match access {
        TableAccess::Fulltext(search) => {
            let source = reader.fulltext(table, search)?;
            let mut scan = FulltextScan::new(source)?;
            retrieval_rows(&mut scan, pipeline, run)
        }
        TableAccess::Ann(search) => {
            let (candidates, source) = reader.ann(table, search, search.count)?;
            let mut scan = AnnScan::new(candidates, source);
            retrieval_rows(&mut scan, pipeline, run)
        }
        TableAccess::Base(selection) => {
            storage = reader.prepare(table)?;
            let Some(selection) = crate::access::resolve(*selection, pipeline.parameters)? else {
                return run(&mut Scan(|| Ok(None)));
            };
            let mut cursor = None;
            run(&mut Scan(|| {
                let cursor = match &mut cursor {
                    Some(cursor) => cursor,
                    None => cursor.insert(reader.scan(&storage, selection)?),
                };
                loop {
                    let Some(row) = cursor.advance()? else {
                        return Ok(None);
                    };
                    if let Some(row) = pipeline.borrowed(&row)? {
                        return Ok(Some(row));
                    }
                }
            }))
        }
        TableAccess::Index { storage: index, value } => {
            storage = reader.prepare(table)?;
            let mut source = index_rows(reader, &storage, index, value, |row| {
                pipeline.borrowed(row).map_err(R::Error::from)
            })?;
            run(&mut source)
        }
        TableAccess::ParallelScan => {
            storage = reader.prepare(table)?;
            let snapshot = reader.snapshot(&storage)?;
            let layout = R::layout(&storage);
            with_partitions(
                [i64::MIN..=-1, 0..=i64::MAX],
                |range, cancelled| {
                    let mut cursor = snapshot.open(range)?;
                    Ok(Scan(move || {
                        if cancelled.load(Ordering::Acquire) {
                            return Ok(None);
                        }
                        let Some(row) = cursor.advance()? else {
                            return Ok(None);
                        };
                        Ok(Some(
                            OwnedRow::materialize(layout, &row).map_err(scalar::Error::from)?,
                        ))
                    }))
                },
                R::WORKER_UNAVAILABLE,
                |input| {
                    run(&mut FilterProject {
                        input,
                        evaluate: |row: OwnedRow<'_>| {
                            if pipeline.steps.is_empty() {
                                return Ok(Some(row.into_values()));
                            }
                            pipeline.borrowed(&row).map_err(R::Error::from)
                        },
                    })
                },
            )
        }
    }
}

fn retrieval_rows<E: From<scalar::Error>>(
    input: &mut dyn BatchSource<Row = Value, Error = E>,
    pipeline: &RowPipeline<'_>,
    run: &mut Run<'_, E>,
) -> Result<(), E> {
    run(&mut FilterProject {
        input,
        evaluate: |value: Value| {
            pipeline.evaluate(RowValues::Borrowed {
                width: 1,
                get: &|slot| (slot == 0).then(|| value.clone()).ok_or(scalar::Error::MissingInput),
            }).map_err(E::from)
        },
    })
}

fn join_rows<R: StatementReader>(
    join: &IndexNestedLoopJoin<R::Table, R::Index>,
    pipeline: &RowPipeline<'_>,
    reader: &R,
    run: &mut Run<'_, R::Error>,
) -> Result<(), R::Error> {
    instantiate(&join.outer, pipeline.parameters, reader, &mut |outer| {
        let inner = reader.prepare(&join.inner.table)?;
        let inner = &inner;
        let probe = |row: Vec<Value>| {
            let key = row.get(join.outer_slot).ok_or(R::INVALID_ROW)?;
            if key.is_null() {
                return Ok(None);
            }
            let key = key.clone();
            index_rows(reader, inner, &join.inner.index, &key, move |base| {
                let width = row.len() + base.layout().len();
                pipeline.evaluate(RowValues::Borrowed {
                    width,
                    get: &|slot| match row.get(slot) {
                        Some(value) => Ok(value.clone()),
                        None => Ok(base.value(slot - row.len())?.into_owned()),
                    },
                }).map_err(R::Error::from)
            }).map(Some)
        };
        run(&mut IndexNestedLoop::new(outer, probe))
    })
}
