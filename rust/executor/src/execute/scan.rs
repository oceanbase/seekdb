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

use super::*;
use crate::plan::TableScanOperator;
use crate::plan::{IndexNestedLoopJoin, Inner, JoinCondition};
use crate::retrieval::{AnnScan, FulltextScan};
use std::sync::atomic::Ordering;

// A cursor can borrow both the table and the index probe. Their addresses
// are fixed before any state is built, even for an unopened CASE branch.
pub(super) struct Resources<R: StatementReader> {
    table: OnceCell<R::Storage>,
    index: OnceCell<R::Probe>,
}

impl<R: StatementReader> Resources<R> {
    pub(super) fn new() -> Self {
        Self {
            table: OnceCell::new(),
            index: OnceCell::new(),
        }
    }
    fn table(&self, reader: &R, table: &R::Table, slots: Option<&[usize]>) -> Result<&R::Storage, R::Error> {
        prepare(&self.table, || match slots {
            Some(slots) => reader.prepare_selected(table, slots),
            None => reader.prepare(table),
        })
    }
    fn index(&self, reader: &R, table: &R::Storage, index: &R::Index) -> Result<&R::Probe, R::Error> {
        prepare(&self.index, || reader.prepare_index(table, index))
    }
}

fn prepare<T, E>(slot: &OnceCell<T>, build: impl FnOnce() -> Result<T, E>) -> Result<&T, E> {
    if let Some(value) = slot.get() {
        return Ok(value);
    }
    let value = build()?;
    Ok(slot.get_or_init(|| value))
}

pub(super) struct ValidateState<'a, R: StatementReader> {
    pub input: &'a Operator<R::Table, R::Index>,
    pub reader: &'a R,
}
impl<R: StatementReader> OperatorState<R::Error> for ValidateState<'_, R> {
    fn next_batch(&mut self, _: &mut RowBatch, _: OuterBindings<'_>) -> Result<(), R::Error> {
        validate_tables(self.input, self.reader)
    }
    fn rescan(&mut self) -> Result<(), R::Error> {
        Ok(())
    }
}

struct TableScanState<'a, R: StatementReader> {
    reader: &'a R,
    table: &'a R::Table,
    storage: &'a Resources<R>,
    slots: Option<&'a [usize]>,
    selection: crate::plan::PrimaryKeySelection,
    parameters: &'a [ScalarValue],
    control: ExecContext<'a>,
    exhausted: bool,
    cursor: Option<R::Cursor<'a>>,
}

impl<R: StatementReader> OperatorState<R::Error> for TableScanState<'_, R> {
    fn next_batch(&mut self, output: &mut RowBatch, _: OuterBindings<'_>) -> Result<(), R::Error> {
        self.control.check()?;
        if self.exhausted {
            return Ok(());
        }
        let table = self.storage.table(self.reader, self.table, self.slots)?;
        if self.cursor.is_none() {
            let Some(bounds) = crate::access::resolve(self.selection, self.parameters)? else {
                return Ok(());
            };
            self.cursor = Some(self.reader.scan(table, bounds)?);
        }
        let layout = R::layout(table);
        let cursor = self.cursor.as_mut().unwrap();
        while output.len() < output.required_rows().get() {
            self.control.check()?;
            let Some(row) = cursor.advance()? else { break };
            output.push(row.into_row_values(layout).map_err(Error::from)?);
        }
        if output.len() < output.required_rows().get() {
            self.exhausted = true;
            self.cursor = None;
        }
        Ok(())
    }
    fn rescan(&mut self) -> Result<(), R::Error> {
        self.exhausted = false;
        self.cursor = None;
        Ok(())
    }
}

type Source<'a, E> = Box<dyn BatchSource<Row = Vec<ScalarValue>, Error = E> + 'a>;

/// Storage adapters supply a new source on each binding, including generated
/// tables and lookups. Rescan drops the old iterator before reading a new key.
struct SourceState<'a, F, E> {
    open: F,
    active: Option<Source<'a, E>>,
}

impl<'a, E, F> OperatorState<E> for SourceState<'a, F, E>
where
    F: FnMut(OuterBindings<'_>) -> Result<Option<Source<'a, E>>, E>,
{
    fn next_batch(&mut self, output: &mut RowBatch, outer: OuterBindings<'_>) -> Result<(), E> {
        if self.active.is_none() {
            self.active = (self.open)(outer)?;
        }
        if let Some(source) = &mut self.active {
            if let Some(rows) = source.next_batch(output.required_rows())? {
                output.replace_rows(rows);
            } else {
                self.active = None;
            }
        }
        Ok(())
    }
    fn rescan(&mut self) -> Result<(), E> {
        self.active = None;
        Ok(())
    }
}

fn source<'a, E: From<Error> + 'a>(
    open: impl FnMut(OuterBindings<'_>) -> Result<Option<Source<'a, E>>, E> + 'a,
) -> State<'a, E> {
    State::new(SourceState { open, active: None })
}

struct SingleColumn<S>(S);
impl<S: BatchSource<Row = ScalarValue>> BatchSource for SingleColumn<S> {
    type Error = S::Error;
    type Row = Vec<ScalarValue>;
    fn next_batch(&mut self, limit: NonZeroUsize) -> Result<Option<Vec<Self::Row>>, S::Error> {
        Ok(self
            .0
            .next_batch(limit)?
            .map(|rows| rows.into_iter().map(|v| vec![v]).collect()))
    }
}

impl<'a, 'plan, R: StatementReader> StateFactory<'a, '_, 'plan, R> {
    fn resource(&mut self) -> Result<&'a Resources<R>, R::Error> {
        self.resources.next().ok_or_else(R::invalid_row)
    }

    pub(super) fn scan(
        &mut self,
        table: &'plan R::Table,
        access: &'plan ScanAccess<R::Index>,
        slots: Option<&'plan [usize]>,
    ) -> Result<State<'a, R::Error>, R::Error> {
        let reader = self.reader;
        let control = self.control;
        let storage = self.resource()?;
        let scope = self.scope;
        let parameters = self.evaluation.parameters;
        match access {
            ScanAccess::Table(PrimaryScan::Serial(selection)) => Ok(State::new(TableScanState {
                reader,
                table,
                storage,
                slots,
                selection: *selection,
                parameters,
                control,
                exhausted: false,
                cursor: None,
            })),
            ScanAccess::Table(PrimaryScan::ParallelRanges(ranges)) => Ok(source(move |_| {
                control.check()?;
                let storage = storage.table(reader, table, None)?;
                let layout = R::layout(storage);
                let snapshot = reader.snapshot(storage)?;
                let gather = crate::gather::start(
                    scope.ok_or_else(R::invalid_row)?,
                    ranges.iter().cloned(),
                    move |range, worker| {
                        let cancelled = worker.cancel.clone();
                        let source = (|| {
                            control.check()?;
                            let mut cursor = snapshot.open(range)?;
                            Ok(Scan(move || {
                                if cancelled.load(Ordering::Acquire) {
                                    return Ok(None);
                                }
                                control.check()?;
                                cursor
                                    .advance()?
                                    .map(|row| row.into_row_values(layout).map_err(Error::from))
                                    .transpose()
                                    .map_err(R::Error::from)
                            }))
                        })();
                        worker.serve(source);
                    },
                    R::worker_unavailable,
                )?;
                Ok(Some(Box::new(gather)))
            })),
            ScanAccess::Secondary { index, key } => Ok(source(move |_| {
                control.check()?;
                let base = storage.table(reader, table, slots)?;
                let index = storage.index(reader, base, index)?;
                if let IndexSearch::Tuple(bounds) = key {
                    let mut rows = reader.tuple_rows(base, index, bounds, &mut || Ok(control.check()?))?;
                    return Ok(Some(Box::new(Scan(move || {
                        control.check()?;
                        rows.next().transpose()
                    }))));
                }
                Ok(Some(Box::new(index_rows(reader, base, index, key, control)?)))
            })),
            ScanAccess::Ann(search) => Ok(source(move |_| {
                let (candidates, lookup) = reader.ann(table, search)?;
                Ok(Some(Box::new(SingleColumn(AnnScan::new(
                    candidates, lookup, control,
                )))))
            })),
            ScanAccess::Fulltext(search) => Ok(source(move |_| {
                let lookup = reader.fulltext(table, search)?;
                Ok(Some(Box::new(SingleColumn(FulltextScan::new(lookup, control)?))))
            })),
        }
    }

    pub(super) fn index_probe(
        &mut self,
        join: &'plan IndexNestedLoopJoin<R::Table, R::Index>,
    ) -> Result<State<'a, R::Error>, R::Error> {
        let storage = self.resource()?;
        let reader = self.reader;
        let control = self.control;
        Ok(source(move |outer| {
            let key = outer
                .and_then(|row| row.get(join.outer_slot.0))
                .ok_or(Error::MissingInput)?;
            if key.is_null() {
                return Ok(None);
            }
            let table = storage.table(reader, &join.inner.table, None)?;
            let index = storage.index(reader, table, &join.inner.index)?;
            Ok(Some(Box::new(index_rows(
                reader,
                table,
                index,
                &IndexSearch::Point(key.clone()),
                control,
            )?)))
        }))
    }

    pub(super) fn join_scan(
        &mut self,
        inner: &'plan Inner<R::Table, R::Index>,
        probe: Option<scalar::InputSlot>,
        condition: &'plan JoinCondition,
    ) -> Result<State<'a, R::Error>, R::Error> {
        Ok(State::new(JoinScanState {
            storage: self.resource()?,
            reader: self.reader,
            control: self.control,
            memory: self.memory,
            evaluation: self.evaluation,
            inner,
            probe: probe.filter(|_| condition.left_nulls.is_none()),
            lookup: condition
                .lookup
                .as_ref()
                .filter(|_| condition.left_nulls.is_none()),
            source: None,
        }))
    }
}

// Only storage handles live in the statement arena. A join owns any replay
// data and its reservation until the entire join is reset or dropped.
enum JoinSource<'a, R: StatementReader + 'a> {
    Table {
        storage: &'a R::Storage,
        cursor: Option<R::Cursor<'a>>,
        exhausted: bool,
    },
    Rows {
        saved: inner::SavedRows<'a>,
        position: usize,
    },
    Lookup(inner::Lookup<'a>),
}

struct JoinScanState<'a, R: StatementReader> {
    storage: &'a Resources<R>,
    reader: &'a R,
    control: ExecContext<'a>,
    memory: &'a MemoryBudget,
    evaluation: Evaluation<'a>,
    inner: &'a Inner<R::Table, R::Index>,
    probe: Option<scalar::InputSlot>,
    lookup: Option<&'a (Vec<scalar::InputSlot>, scalar::InputSlot)>,
    source: Option<JoinSource<'a, R>>,
}

impl<'a, R: StatementReader> JoinScanState<'a, R> {
    fn prepare(&self) -> Result<JoinSource<'a, R>, R::Error> {
        match self.inner {
            Inner::Table(table) => {
                let storage = self.storage.table(self.reader, table, None)?;
                if let Some((slots, key)) = self.lookup {
                    if let Some(lookup) =
                        inner::Lookup::build(storage, self.reader, slots, *key, self.control, self.memory)?
                    {
                        return Ok(JoinSource::Lookup(lookup));
                    }
                }
                Ok(JoinSource::Table {
                    storage,
                    cursor: None,
                    exhausted: false,
                })
            }
            Inner::Query(plan) => Ok(JoinSource::Rows {
                saved: inner::materialize(plan, self.evaluation, self.reader, self.control, self.memory)?,
                position: 0,
            }),
        }
    }
}

impl<R: StatementReader> OperatorState<R::Error> for JoinScanState<'_, R> {
    fn next_batch(&mut self, output: &mut RowBatch, outer: OuterBindings<'_>) -> Result<(), R::Error> {
        let bounds = if let Some(slot) = self.probe {
            let key = outer.and_then(|row| row.get(slot.0)).ok_or(Error::MissingInput)?;
            if key.is_null() {
                return Ok(());
            }
            ScanBounds::PrimaryKey(key.as_i64().ok().flatten().ok_or_else(R::invalid_row)?)
        } else {
            ScanBounds::Full
        };
        if self.source.is_none() {
            self.source = Some(self.prepare()?);
        }
        match self.source.as_mut().unwrap() {
            JoinSource::Table {
                storage,
                cursor,
                exhausted,
            } => {
                if *exhausted {
                    return Ok(());
                }
                if cursor.is_none() {
                    *cursor = Some(self.reader.scan(storage, bounds)?);
                }
                let active = cursor.as_mut().unwrap();
                while output.len() < output.required_rows().get() {
                    self.control.check()?;
                    let Some(row) = active.advance()? else { break };
                    output.push(row.into_row_values(R::layout(storage)).map_err(Error::from)?);
                }
                if output.len() < output.required_rows().get() {
                    *exhausted = true;
                    *cursor = None;
                }
            }
            JoinSource::Rows { saved, position } => {
                for row in saved.values[*position..]
                    .iter()
                    .take(output.required_rows().get())
                {
                    self.control.check()?;
                    output.push(row.clone());
                    *position += 1;
                }
            }
            JoinSource::Lookup(lookup) => {
                lookup.next_batch::<R::Error>(output, outer.ok_or_else(R::invalid_row)?, self.control)?;
            }
        }
        Ok(())
    }

    fn rebind(&mut self) -> Result<(), R::Error> {
        match &mut self.source {
            Some(JoinSource::Table {
                cursor, exhausted, ..
            }) => {
                *cursor = None;
                *exhausted = false;
            }
            Some(JoinSource::Rows { position, .. }) => *position = 0,
            Some(JoinSource::Lookup(lookup)) => lookup.rebind(),
            None => {}
        }
        Ok(())
    }

    fn rescan(&mut self) -> Result<(), R::Error> {
        self.source = None;
        Ok(())
    }
}

// LIMIT 0 validates tables without opening a cursor or worker.
fn validate_tables<R: StatementReader>(
    mut node: &Operator<R::Table, R::Index>,
    reader: &R,
) -> Result<(), R::Error> {
    while let Some(input) = node.unary_input() {
        node = input;
    }
    match node {
        Operator::Append { children } => {
            for child in children {
                validate_tables(child, reader)?;
            }
        }
        Operator::FunctionScan { .. } => {}
        Operator::TableScan(TableScanOperator {
            access: ScanAccess::Ann(_) | ScanAccess::Fulltext(_),
            ..
        })
        | Operator::OneRow
        | Operator::Values { .. } => {}
        Operator::TableScan(TableScanOperator { table, .. }) => {
            reader.prepare(table)?;
        }
        Operator::ScalarApply { outer, probes } => {
            validate_tables(outer, reader)?;
            for probe in probes {
                validate_tables(&probe.input, reader)?;
            }
        }
        Operator::NestedLoop { outer, inner, .. } | Operator::SubqueryFilter { outer, inner, .. } => {
            validate_tables(outer, reader)?;
            match inner {
                crate::plan::Inner::Table(table) => {
                    reader.prepare(table)?;
                }
                crate::plan::Inner::Query(plan) => validate_tables(&plan.root, reader)?,
            }
        }
        Operator::IndexNestedLoopJoin(join) => {
            validate_tables(&join.outer, reader)?;
            reader.prepare(&join.inner.table)?;
        }
        _ => unreachable!("unary inputs have been traversed"),
    }
    Ok(())
}

fn index_rows<'a, R: IndexReader>(
    reader: &'a R,
    table: &'a R::Storage,
    index: &'a R::Probe,
    key: &IndexSearch,
    control: ExecContext<'a>,
) -> Result<impl BatchSource<Row = Vec<ScalarValue>, Error = R::Error> + 'a, R::Error> {
    control.check()?;
    let mut keys = match key {
        IndexSearch::Point(v) if v.is_null() => None,
        IndexSearch::SignedRange { lower, upper } if lower > upper => None,
        _ => Some(reader.lookup(table, index, key)?),
    };
    let layout = R::layout(table);
    Ok(Scan(move || loop {
        control.check()?;
        let Some(key) = keys.as_mut().and_then(Iterator::next).transpose()? else {
            return Ok(None);
        };
        let mut point = reader.scan(table, ScanBounds::PrimaryKey(key))?;
        if let Some(base) = point.advance()? {
            return Ok(Some(base.into_row_values(layout).map_err(Error::from)?));
        };
    }))
}
