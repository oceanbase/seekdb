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
use std::sync::atomic::Ordering;

use physical_plan::{
    AnnSearch, FulltextSearch, IndexJoin, PhysicalQuery, Projection, ReadOperator, ReadSource, RowSelection,
    TableAccess,
};
use row_data::{OwnedRow, Row, RowEncoder, RowLayout, Value, ValueRef};

use crate::retrieval::{AnnScan, CandidateLookup, FulltextScan, FulltextSource};
use crate::operators::pipeline;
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

    fn prepare(&mut self, table: &Self::Table) -> Result<Self::Storage, Self::Error>;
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

fn qualify(
    project: &Projection,
    row: &(impl Row + ?Sized),
    parameters: &[Value],
) -> Result<Option<Vec<Value>>, scalar::Error> {
    if project.expressions.matches_filter_with_parameters(&project.filter, row, parameters)? {
        Ok(Some(crate::project(project, row, parameters).collect::<Result<_, _>>()?))
    } else {
        Ok(None)
    }
}

struct BatchOutput<'a, E: RowEncoder> {
    max_rows: NonZeroUsize,
    operators: &'a [ReadOperator],
    layout: &'a RowLayout,
    encoder: &'a mut E,
    emit: &'a mut dyn FnMut(Vec<E::Output>) -> Result<(), E::Error>,
}

impl<E: RowEncoder> BatchOutput<'_, E>
where E::Error: From<scalar::Error>,
{
    fn run(
        &mut self,
        source: impl BatchSource<Row = Vec<Value>, Error = E::Error>,
        check: impl Fn() -> Result<(), E::Error>,
    ) -> Result<(), E::Error> {
        match self.operators {
            [] => self.pull(source),
            [ReadOperator::Limit(count)] => self.pull(Limit::new(source, *count)),
            operators => self.pull(pipeline(source, operators, &check)),
        }
    }

    fn pull(&mut self, mut root: impl BatchSource<Row = Vec<Value>, Error = E::Error>) -> Result<(), E::Error> {
        while let Some(batch) = root.next_batch(self.max_rows)? {
            let batch = batch.into_iter().map(|row| {
                self.encoder.encode(self.layout, row.into_iter().take(self.layout.len()).map(Ok))
            }).collect::<Result<_, _>>()?;
            (self.emit)(batch)?;
        }
        Ok(())
    }
}

/// Preserve index and base cursor lifetimes while passing each borrowed base row to its consumer.
fn index_rows<'a, R: StatementReader, O: 'a>(
    reader: &'a R,
    table: &'a R::Storage,
    index: &'a R::Index,
    key: &Value,
    mut consume: impl FnMut(&dyn Row) -> Result<Option<O>, R::Error> + 'a,
) -> Result<impl BatchSource<Row = O, Error = R::Error> + 'a, R::Error> {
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

/// Open the selected access path and pull the physical root to completion.
pub fn execute<R, E>(
    plan: &PhysicalQuery<R::Table, R::Index>,
    parameters: &[Value],
    reader: &mut R,
    encoder: &mut E,
    max_rows: NonZeroUsize,
    mut emit: impl FnMut(Vec<E::Output>) -> Result<(), R::Error>,
) -> Result<(), R::Error>
where
    R: StatementReader,
    E: RowEncoder<Error = R::Error>,
{
    let PhysicalQuery { input, project, operators, output } = plan;
    let count = match operators.last() {
        Some(ReadOperator::Limit(count)) => *count,
        _ => u64::MAX,
    };
    let mut output = BatchOutput { max_rows, operators, layout: output, encoder, emit: &mut emit };
    match input {
        ReadSource::Singleton => {
            let layout = RowLayout::new(Vec::new());
            let mut row = Some(OwnedRow::nulls(&layout));
            output.run(Scan(|| match row.take() {
                Some(row) => qualify(project, &row, parameters).map_err(R::Error::from),
                None => Ok(None),
            }), || reader.check())
        }
        ReadSource::Table { table, access } => {
            execute_table(table, access, project, count, reader, &mut output, parameters)
        }
        ReadSource::Join(join) => execute_join(join, project, count, reader, &mut output, parameters),
    }
}

fn execute_table<R, E>(
    table: &R::Table,
    input: &TableAccess<R::Index>,
    project: &Projection,
    count: u64,
    reader: &mut R,
    output: &mut BatchOutput<'_, E>,
    parameters: &[Value],
) -> Result<(), R::Error>
where
    R: StatementReader,
    E: RowEncoder<Error = R::Error>,
{
    let storage = if matches!(&input, TableAccess::Ann(_) | TableAccess::Fulltext(_)) {
        None
    } else {
        Some(reader.prepare(table)?)
    };
    if count == 0 {
        return Ok(());
    }
    match input {
        TableAccess::Fulltext(search) => {
            let source = reader.fulltext(table, search)?;
            let mut scan = FulltextScan::new(source, &project.output)?;
            output.run(FilterProject {
                input: &mut scan,
                evaluate: |row| qualify(project, &row, parameters).map_err(R::Error::from),
            }, || reader.check())
        }
        TableAccess::Ann(search) => {
            let (candidates, source) = reader.ann(table, search, count)?;
            let mut scan = AnnScan::new(candidates, source, &project.output);
            output.run(FilterProject {
                input: &mut scan,
                evaluate: |row| qualify(project, &row, parameters).map_err(R::Error::from),
            }, || reader.check())
        }
        TableAccess::Base(selection) => {
            let Some(selection) = crate::access::resolve(*selection, parameters)? else {
                return output.run(Scan(|| Ok(None)), || reader.check());
            };
            let mut cursor = reader.scan(storage.as_ref().ok_or(R::INVALID_ROW)?, selection)?;
            output.run(
                Scan(|| loop {
                    let Some(row) = cursor.advance()? else {
                        return Ok(None);
                    };
                    if let Some(row) = qualify(project, &row, parameters).map_err(R::Error::from)? {
                        return Ok(Some(row));
                    }
                }),
                || reader.check(),
            )
        }
        TableAccess::Index {
            storage: index,
            value,
        } => {
            let source = index_rows(reader, storage.as_ref().ok_or(R::INVALID_ROW)?, index, value, |row| {
                qualify(project, row, parameters).map_err(R::Error::from)
            })?;
            output.run(source, || reader.check())
        }
        TableAccess::ParallelScan => {
            let storage = storage.as_ref().ok_or(R::INVALID_ROW)?;
            let snapshot = reader.snapshot(storage)?;
            let layout = R::layout(storage);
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
                    output.run(
                        FilterProject {
                            input,
                            evaluate: |row| qualify(project, &row, parameters).map_err(R::Error::from),
                        },
                        || reader.check(),
                    )
                },
            )
        }
    }
}

struct JoinedRow<'a> {
    layout: &'a RowLayout,
    outer: &'a [Value],
    inner: &'a dyn Row,
}

impl Row for JoinedRow<'_> {
    fn layout(&self) -> &RowLayout {
        self.layout
    }
    fn value(&self, slot: usize) -> Result<ValueRef<'_>, row_data::Error> {
        match self.outer.get(slot) {
            Some(value) => Ok(value.as_ref()),
            None => self.inner.value(slot - self.outer.len()),
        }
    }
}

fn execute_join<R, E>(
    input: &IndexJoin<R::Table, R::Index>,
    project: &Projection,
    count: u64,
    reader: &mut R,
    output: &mut BatchOutput<'_, E>,
    parameters: &[Value],
) -> Result<(), R::Error>
where
    R: StatementReader,
    E: RowEncoder<Error = R::Error>,
{
    let outer = reader.prepare(&input.outer)?;
    let inner = reader.prepare(&input.inner)?;
    if count == 0 {
        return Ok(());
    }
    let layout = RowLayout::new(
        [R::layout(&outer), R::layout(&inner)]
            .into_iter()
            .flat_map(|layout| (0..layout.len()).map(move |slot| *layout.column(slot).unwrap()))
            .collect(),
    );
    let reader = &*reader;
    let mut cursor = reader.scan(&outer, RowSelection::Full)?;
    let outer_scan = Scan(|| {
        cursor
            .advance()?
            .map(|row| {
                (0..row.layout().len())
                    .map(|slot| {
                        Ok(row
                            .value(slot)
                            .map_err(scalar::Error::from)?
                            .into_owned())
                    })
                    .collect::<Result<Vec<_>, R::Error>>()
            })
            .transpose()
    });
    let probe = |row: Vec<Value>| {
        let Some(key) = row.get(input.outer_slot) else {
            return Err(R::INVALID_ROW);
        };
        if key.is_null() {
            return Ok(None);
        }
        let layout = &layout;
        let key = key.clone();
        index_rows(reader, &inner, &input.index, &key, move |base| {
            let pair = JoinedRow {
                layout,
                outer: &row,
                inner: base,
            };
            qualify(project, &pair, parameters).map_err(R::Error::from)
        })
        .map(Some)
    };
    output.run(IndexNestedLoop::new(outer_scan, probe), || reader.check())
}
