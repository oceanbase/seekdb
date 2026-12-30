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

//! Hashed set operations over disk partitions.
//!
//! Keys stay in one hash table until a new key would cross the hash
//! target. From then on rows for unknown keys are written to hash
//! partitions, and after the input ends every partition replays the same
//! algorithm on a table of its own. The build input precedes the probe
//! input inside every partition too, so a replay sees the build counts it
//! would have seen in memory, and a key is never both resident and spilled.

use std::collections::VecDeque;

use physical_expr::Error;
use physical_plan::SortKey;
use sql_types::{query::SetOperator, RowLayout};
use values::ScalarValue;

use super::{group_keys, probe_set_count, tuple_hash};
use crate::operator::memory::{retained_bytes, MemoryBudget, Reservation};
use crate::operator::query::{Pull, Run};
use crate::operator::spill::{PartitionMeta, PartitionSpec, RowCodec, SpillPartition, SpilledRows};
use crate::operator::MemoryLimit;

/// Partitions written at the first level, as for hashed aggregation.
const FIRST_LEVEL_PARTITIONS: usize = 16;

enum Failure {
    Query(Error),
    Limit(MemoryLimit),
}

impl From<Error> for Failure {
    fn from(error: Error) -> Self {
        Self::Query(error)
    }
}

impl From<MemoryLimit> for Failure {
    fn from(limit: MemoryLimit) -> Self {
        Self::Limit(limit)
    }
}

impl Failure {
    fn into_operator<E: From<Error> + From<MemoryLimit>>(self) -> E {
        match self {
            Self::Query(error) => error.into(),
            Self::Limit(limit) => limit.into(),
        }
    }
}

/// One spilled partition with its row count and the spec that split it.
type Spilled = (SpillPartition, PartitionMeta, PartitionSpec);

/// What replaying one partition produces: the rows to emit, the partitions
/// it was split into when it still did not fit, and the I/O it performed.
#[allow(clippy::type_complexity)]
type Replayed = (
    VecDeque<Vec<ScalarValue>>,
    VecDeque<Spilled>,
    super::HashAggStats,
);

/// Outcome of applying a row to the resident keys.
enum Applied {
    /// The key is resident; carry the row to emit, if any.
    Resident(Option<Vec<ScalarValue>>),
    /// The key is unknown; the hash selects its partition.
    Absent(u32),
}

/// Per-key state of one set operation, held by the resident table.
trait SetKeys {
    fn advance(
        &mut self,
        row: &[ScalarValue],
        probe: bool,
        layout: &RowLayout,
        keys: &[SortKey],
    ) -> Result<Applied, Failure>;
    /// Register a key seen for the first time and return the row to emit.
    fn insert(
        &mut self,
        row: &[ScalarValue],
        probe: bool,
        layout: &RowLayout,
        keys: &[SortKey],
    ) -> Result<Option<Vec<ScalarValue>>, Failure>;
    /// Whether an entry for `row` would cross the hash target.
    fn exceeds(&self, row: &[ScalarValue]) -> bool;
    /// Bytes of the resident table and its key state, for the peak.
    fn bytes(&self) -> usize;
}

impl SetKeys for Box<dyn SetKeys> {
    fn advance(
        &mut self,
        row: &[ScalarValue],
        probe: bool,
        layout: &RowLayout,
        keys: &[SortKey],
    ) -> Result<Applied, Failure> {
        (**self).advance(row, probe, layout, keys)
    }

    fn insert(
        &mut self,
        row: &[ScalarValue],
        probe: bool,
        layout: &RowLayout,
        keys: &[SortKey],
    ) -> Result<Option<Vec<ScalarValue>>, Failure> {
        (**self).insert(row, probe, layout, keys)
    }

    fn exceeds(&self, row: &[ScalarValue]) -> bool {
        (**self).exceeds(row)
    }

    fn bytes(&self) -> usize {
        (**self).bytes()
    }
}

/// Plain keys: one build count per key.
struct Plain {
    operator: SetOperator,
    table: tuple_hash::Table<usize>,
}

impl Plain {
    fn new(operator: SetOperator, budget: &MemoryBudget) -> Self {
        Self {
            operator,
            table: tuple_hash::Table::new(budget),
        }
    }
}

impl SetKeys for Plain {
    fn advance(
        &mut self,
        row: &[ScalarValue],
        probe: bool,
        layout: &RowLayout,
        keys: &[SortKey],
    ) -> Result<Applied, Failure> {
        let (hash, found) = self.table.lookup::<Failure>(row, layout, keys)?;
        let Some(index) = found else {
            return Ok(Applied::Absent(hash));
        };
        let count = self.table.at(index)?;
        Ok(Applied::Resident(if probe {
            probe_set_count(count, self.operator)?.then(|| row.to_vec())
        } else {
            *count += 1;
            None
        }))
    }

    fn insert(
        &mut self,
        row: &[ScalarValue],
        probe: bool,
        _layout: &RowLayout,
        _keys: &[SortKey],
    ) -> Result<Option<Vec<ScalarValue>>, Failure> {
        use SetOperator::*;
        // A probe row of a key the build side never produced is decided
        // here for good: EXCEPT keeps it once, EXCEPT ALL every time.
        let keep = probe && matches!(self.operator, Except | ExceptAll);
        if !probe || self.operator == Except {
            self.table
                .insert_absent(1, Self::ENTRY_BYTES)
                .map_err(Failure::from)?;
        }
        Ok(keep.then(|| row.to_vec()))
    }

    fn exceeds(&self, _row: &[ScalarValue]) -> bool {
        self.table.exceeds_target(Self::ENTRY_BYTES)
    }

    fn bytes(&self) -> usize {
        self.table.bytes()
    }
}

impl Plain {
    const ENTRY_BYTES: usize = 2 * size_of::<usize>();
}

/// Record keys keep one build row's image so image operators see the exact
/// representation; `INTERSECT` emits that representative.
struct Records {
    operator: SetOperator,
    table: tuple_hash::Table<(usize, Option<Vec<ScalarValue>>)>,
    retained: Reservation,
}

impl Records {
    fn new(operator: SetOperator, budget: &MemoryBudget) -> Self {
        Self {
            operator,
            table: tuple_hash::Table::new(budget),
            retained: budget.reserve(),
        }
    }
}

/// Advance one record entry: build rows count and may become the
/// representative, probe rows consume the count and emit it.
fn advance_entry(
    retained: &mut Reservation,
    operator: SetOperator,
    entry: &mut (usize, Option<Vec<ScalarValue>>),
    row: &[ScalarValue],
    probe: bool,
) -> Result<Option<Vec<ScalarValue>>, Failure> {
    let intersect = matches!(operator, SetOperator::Intersect | SetOperator::IntersectAll);
    if probe != intersect && entry.1.is_none() {
        retained.grow(retained_bytes(row, row.len()))?;
        entry.1 = Some(row.to_vec());
    }
    if !probe {
        entry.0 += 1;
        return Ok(None);
    }
    Ok(if probe_set_count(&mut entry.0, operator)? {
        Some(entry.1.as_ref().ok_or(Error::InvalidProgram)?.clone())
    } else {
        None
    })
}

impl SetKeys for Records {
    fn advance(
        &mut self,
        row: &[ScalarValue],
        probe: bool,
        layout: &RowLayout,
        keys: &[SortKey],
    ) -> Result<Applied, Failure> {
        let (hash, found) = self.table.lookup::<Failure>(row, layout, keys)?;
        let Some(index) = found else {
            return Ok(Applied::Absent(hash));
        };
        let emitted = advance_entry(
            &mut self.retained,
            self.operator,
            self.table.at(index)?,
            row,
            probe,
        )?;
        Ok(Applied::Resident(emitted))
    }

    fn insert(
        &mut self,
        row: &[ScalarValue],
        probe: bool,
        _layout: &RowLayout,
        _keys: &[SortKey],
    ) -> Result<Option<Vec<ScalarValue>>, Failure> {
        let bytes = self.entry_bytes(row);
        let entry = self
            .table
            .insert_absent((0, None), bytes)
            .map_err(Failure::from)?;
        advance_entry(&mut self.retained, self.operator, entry, row, probe)
    }

    fn exceeds(&self, row: &[ScalarValue]) -> bool {
        self.table.exceeds_target(self.entry_bytes(row))
    }

    fn bytes(&self) -> usize {
        self.table.bytes() + self.retained.bytes()
    }
}

impl Records {
    /// The count and the representative slot; the representative row
    /// itself is charged to `retained` when it is kept.
    fn entry_bytes(&self, _row: &[ScalarValue]) -> usize {
        4 * size_of::<usize>()
    }
}

/// Rows of one hashed set operation: resident keys, the disk partitions
/// of the others and the rows still to emit.
struct Partitioned<'a, K: SetKeys> {
    keys: K,
    layout: &'a RowLayout,
    keys_spec: &'a [SortKey],
    budget: &'a MemoryBudget,
    // Partitions to open when the table overflows; `None` when the hash
    // bits are exhausted and an overflow is a memory error.
    next_spec: Option<PartitionSpec>,
    spilled: Option<SpilledRows>,
    partitions: VecDeque<(SpillPartition, PartitionMeta, PartitionSpec)>,
    output: VecDeque<Vec<ScalarValue>>,
    stats: super::HashAggStats,
}

impl<'a, K: SetKeys> Partitioned<'a, K> {
    fn new(
        keys: K,
        layout: &'a RowLayout,
        keys_spec: &'a [SortKey],
        budget: &'a MemoryBudget,
        next_spec: Option<PartitionSpec>,
    ) -> Self {
        Self {
            keys,
            layout,
            keys_spec,
            budget,
            next_spec,
            spilled: None,
            partitions: VecDeque::new(),
            output: VecDeque::new(),
            // PostgreSQL counts one batch while everything stays in memory.
            stats: super::HashAggStats {
                batches: 1,
                ..Default::default()
            },
        }
    }

    /// Peak of the resident table and the rows waiting to be emitted.
    fn measure(&mut self) {
        let bytes = self.keys.bytes()
            + self
                .output
                .iter()
                .map(|row| retained_bytes(row, row.len()))
                .sum::<usize>();
        self.stats.peak_kb = self.stats.peak_kb.max(bytes.div_ceil(1024));
    }

    fn switch(&mut self) -> Result<(), Failure> {
        let (Some(store), Some(quota), Some(spec)) = (
            self.budget.spill_store.as_ref(),
            self.budget.spill.as_ref(),
            self.next_spec,
        ) else {
            return Err(MemoryLimit.into());
        };
        self.spilled = Some(SpilledRows::open(store, quota, self.layout, spec)?);
        self.stats.batches = spec.count() as u32;
        Ok(())
    }

    /// Feed one row; `tag` names its side and is reattached on disk.
    fn ingest(&mut self, row: &[ScalarValue], tag: &ScalarValue) -> Result<(), Failure> {
        let probe = tag.truth().map_err(Error::from)? == values::Truth::True;
        let hash = match self.keys.advance(row, probe, self.layout, self.keys_spec)? {
            Applied::Resident(emitted) => {
                if let Some(emitted) = emitted {
                    self.output.push_back(emitted);
                }
                return Ok(());
            }
            Applied::Absent(hash) => hash,
        };
        if self.spilled.is_none() && !self.keys.exceeds(row) {
            match self.keys.insert(row, probe, self.layout, self.keys_spec) {
                Ok(emitted) => {
                    if let Some(emitted) = emitted {
                        self.output.push_back(emitted);
                    }
                    return Ok(());
                }
                Err(Failure::Limit(_)) => self.switch()?,
                Err(error) => return Err(error),
            }
        } else if self.spilled.is_none() {
            self.switch()?;
        }
        let mut tagged = row.to_vec();
        tagged.push(tag.clone());
        self.spilled
            .as_mut()
            .ok_or(Error::InvalidProgram)?
            .write(&tagged, hash)?;
        self.measure();
        Ok(())
    }

    /// Finish the input: open the partitions written so far.
    fn finish_input(
        &mut self,
    ) -> Result<VecDeque<(SpillPartition, PartitionMeta, PartitionSpec)>, Failure> {
        let mut partitions = std::mem::take(&mut self.partitions);
        if let Some(spilled) = self.spilled.take() {
            partitions.extend(spilled.into_partitions()?);
        }
        Ok(partitions)
    }
}

/// The hashed set operation. The build input is drained before the probe
/// input; every row carries a trailing tag naming its side.
#[allow(clippy::too_many_arguments)]
pub fn hash_set_op<E: From<Error> + From<MemoryLimit>>(
    child: &mut Pull<'_, E>,
    layout: &RowLayout,
    keys: &[SortKey],
    operator: SetOperator,
    budget: &MemoryBudget,
    check: &dyn Fn() -> Result<(), E>,
    run: &mut Run<'_, E>,
    record: &dyn Fn(super::HashAggStats),
) -> Result<(), E> {
    // A record's original representation is visible to image operators,
    // so record keys keep a build representative.
    let records = keys.iter().any(|k| {
        layout
            .column(k.slot.0)
            .is_some_and(|c| c.sql_type.record_fields().is_some())
    });
    let make: SetKeysOf = if records {
        |operator, budget| Box::new(Records::new(operator, budget)) as Box<dyn SetKeys>
    } else {
        |operator, budget| Box::new(Plain::new(operator, budget)) as Box<dyn SetKeys>
    };
    run_partitioned(
        child,
        layout,
        keys,
        operator,
        budget,
        check,
        run,
        make,
        PartitionSpec::new(FIRST_LEVEL_PARTITIONS),
        record,
    )
}

/// Build the per-key state of one level: resident keys own their table and
/// their reservation, so no borrow crosses a level.
type SetKeysOf = fn(SetOperator, &MemoryBudget) -> Box<dyn SetKeys>;

/// Read one spilled partition into a fresh table, splitting it further when
/// that table overflows; the file is intact, so a partial table is discarded.
#[allow(clippy::too_many_arguments)]
fn replay<E: From<Error> + From<MemoryLimit>>(
    make: SetKeysOf,
    operator: SetOperator,
    mut partition: SpillPartition,
    spec: PartitionSpec,
    layout: &RowLayout,
    keys: &[SortKey],
    budget: &MemoryBudget,
    check: &dyn Fn() -> Result<(), E>,
) -> Result<Replayed, E> {
    let codec = RowCodec::new(layout.clone());
    let mut state = Partitioned::new(make(operator, budget), layout, keys, budget, spec.split());
    {
        let mut reader = partition.reader()?;
        while let Some(mut row) = reader.next_row(&codec)? {
            check()?;
            let tag = row.pop().ok_or(Error::MissingInput)?;
            state
                .ingest(&row, &tag)
                .map_err(Failure::into_operator::<E>)?;
        }
    }
    state.stats.account(&partition);
    let partitions = state.finish_input().map_err(Failure::into_operator::<E>)?;
    Ok((std::mem::take(&mut state.output), partitions, state.stats))
}

#[allow(clippy::too_many_arguments)]
fn run_partitioned<E: From<Error> + From<MemoryLimit>>(
    child: &mut Pull<'_, E>,
    layout: &RowLayout,
    keys: &[SortKey],
    operator: SetOperator,
    budget: &MemoryBudget,
    check: &dyn Fn() -> Result<(), E>,
    run: &mut Run<'_, E>,
    make: SetKeysOf,
    first_spec: PartitionSpec,
    record: &dyn Fn(super::HashAggStats),
) -> Result<(), E> {
    let mut state = Partitioned::new(
        make(operator, budget),
        layout,
        keys,
        budget,
        Some(first_spec),
    );
    let mut input_done = false;
    run(&mut |max| {
        let mut out = Vec::new();
        loop {
            while let Some(row) = state.output.pop_front() {
                check()?;
                out.push(row);
                if out.len() == max.get() {
                    return Ok(Some(out));
                }
            }
            if !input_done {
                let Some(rows) = child(max)? else {
                    input_done = true;
                    state.partitions = state.finish_input().map_err(Failure::into_operator::<E>)?;
                    state.measure();
                    continue;
                };
                for mut row in rows {
                    check()?;
                    let tag = row.pop().ok_or(Error::MissingInput)?;
                    state
                        .ingest(&row, &tag)
                        .map_err(Failure::into_operator::<E>)?;
                }
                continue;
            }
            if let Some((partition, meta, spec)) = state.partitions.pop_front() {
                if meta.rows != 0 {
                    let (output, partitions, stats) =
                        replay::<E>(make, operator, partition, spec, layout, keys, budget, check)?;
                    state.output.extend(output);
                    state.partitions.extend(partitions);
                    state.stats.merge(stats);
                }
                continue;
            }
            return Ok((!out.is_empty()).then_some(out));
        }
    })?;
    record(state.stats);
    Ok(())
}

/// Hashed DISTINCT: group keys in memory until they do not fit, then the
/// rows of unknown keys in hash partitions, each deduplicated on its own.
#[allow(clippy::too_many_arguments)]
pub fn hash_distinct<E: From<Error> + From<MemoryLimit>>(
    child: &mut Pull<'_, E>,
    layout: &RowLayout,
    keys: &[SortKey],
    exprs: &[physical_plan::AggregateExpr],
    check: &dyn Fn() -> Result<(), E>,
    budget: &MemoryBudget,
    run: &mut Run<'_, E>,
    record: &dyn Fn(super::HashAggStats),
) -> Result<(), E> {
    let mut distinct = Distinct::new(budget, Some(PartitionSpec::new(FIRST_LEVEL_PARTITIONS)));
    let mut pending = VecDeque::<(SpillPartition, PartitionMeta, PartitionSpec)>::new();
    // One batch while the resident table holds every key.
    let mut stats = super::HashAggStats {
        batches: 1,
        ..Default::default()
    };
    let mut input_done = false;
    run(&mut |max| {
        let mut out = Vec::new();
        loop {
            while let Some(key) = distinct.output.pop_front() {
                check()?;
                out.push(
                    Group {
                        key,
                        states: std::iter::repeat_with(State::default)
                            .take(exprs.len())
                            .collect(),
                        charged: 0,
                    }
                    .emit(keys, exprs)?,
                );
                if out.len() == max.get() {
                    return Ok(Some(out));
                }
            }
            if !input_done {
                let Some(rows) = child(max)? else {
                    input_done = true;
                    distinct.measure();
                    let partitions = distinct.finish().map_err(Failure::into_operator::<E>)?;
                    stats.merge(distinct.stats);
                    pending.extend(partitions);
                    continue;
                };
                for row in rows {
                    check()?;
                    distinct
                        .ingest(&row, layout, keys)
                        .map_err(Failure::into_operator::<E>)?;
                }
                continue;
            }
            if let Some((partition, meta, spec)) = pending.pop_front() {
                if meta.rows != 0 {
                    let (output, partitions, replayed) =
                        replay_distinct::<E>(partition, spec, layout, keys, budget, check)?;
                    distinct.output.extend(output);
                    pending.extend(partitions);
                    stats.merge(replayed);
                }
                continue;
            }
            return Ok((!out.is_empty()).then_some(out));
        }
    })?;
    record(stats);
    Ok(())
}

use super::{Group, State};

/// Resident distinct keys, the partitions of the others and the keys left
/// to emit.
struct Distinct {
    budget: MemoryBudget,
    table: Option<tuple_hash::Table<Vec<ScalarValue>>>,
    // Partitions to open when the table overflows; `None` once the hash
    // bits are exhausted.
    next_spec: Option<PartitionSpec>,
    spilled: Option<SpilledRows>,
    output: VecDeque<Vec<ScalarValue>>,
    stats: super::HashAggStats,
}

impl Distinct {
    fn new(budget: &MemoryBudget, next_spec: Option<PartitionSpec>) -> Self {
        Self {
            budget: budget.clone(),
            table: Some(tuple_hash::Table::new(budget)),
            next_spec,
            spilled: None,
            output: VecDeque::new(),
            // PostgreSQL counts one batch while everything stays in memory.
            stats: super::HashAggStats {
                batches: 1,
                ..Default::default()
            },
        }
    }

    /// Peak of the resident table and the keys waiting to be emitted.
    fn measure(&mut self) {
        let bytes = self.table.as_ref().map_or(0, |table| table.bytes())
            + self
                .output
                .iter()
                .map(|row| retained_bytes(row, row.len()))
                .sum::<usize>();
        self.stats.peak_kb = self.stats.peak_kb.max(bytes.div_ceil(1024));
    }

    /// Remember a row's key, or write the row to its partition once the
    /// table is full.
    fn ingest(
        &mut self,
        row: &[ScalarValue],
        layout: &RowLayout,
        keys: &[SortKey],
    ) -> Result<(), Failure> {
        let (hash, found) = self
            .table
            .as_mut()
            .ok_or(Error::InvalidProgram)?
            .lookup::<Failure>(row, layout, keys)?;
        if found.is_some() {
            return Ok(());
        }
        if self.spilled.is_none() {
            let values = group_keys(row, keys)?;
            let bytes = retained_bytes(&values, values.len());
            let table = self.table.as_mut().ok_or(Error::InvalidProgram)?;
            let resident =
                !table.exceeds_target(bytes) && table.insert_absent(values, bytes).is_ok();
            if resident {
                return Ok(());
            }
            self.switch(layout)?;
        }
        self.spilled
            .as_mut()
            .ok_or(Error::InvalidProgram)?
            .write(row, hash)?;
        self.measure();
        Ok(())
    }

    fn switch(&mut self, layout: &RowLayout) -> Result<(), Failure> {
        let (Some(store), Some(quota), Some(spec)) = (
            self.budget.spill_store.as_ref(),
            self.budget.spill.as_ref(),
            self.next_spec,
        ) else {
            return Err(MemoryLimit.into());
        };
        self.spilled = Some(SpilledRows::open(store, quota, layout, spec)?);
        self.stats.batches = spec.count() as u32;
        Ok(())
    }

    /// End of input: the resident keys are emitted, the partitions replayed.
    fn finish(
        &mut self,
    ) -> Result<VecDeque<(SpillPartition, PartitionMeta, PartitionSpec)>, Failure> {
        if let Some(table) = self.table.take() {
            self.output.extend(table.into_groups());
        }
        match self.spilled.take() {
            Some(spilled) => Ok(spilled.into_partitions()?.into_iter().collect()),
            None => Ok(VecDeque::new()),
        }
    }
}

/// Deduplicate one partition on a fresh table, splitting it further when
/// that table overflows; the file is intact, so a partial table is dropped.
fn replay_distinct<E: From<Error> + From<MemoryLimit>>(
    mut partition: SpillPartition,
    spec: PartitionSpec,
    layout: &RowLayout,
    keys: &[SortKey],
    budget: &MemoryBudget,
    check: &dyn Fn() -> Result<(), E>,
) -> Result<Replayed, E> {
    let codec = RowCodec::new(layout.clone());
    let mut distinct = Distinct::new(budget, spec.split());
    {
        let mut reader = partition.reader()?;
        while let Some(row) = reader.next_row(&codec)? {
            check()?;
            distinct
                .ingest(&row, layout, keys)
                .map_err(Failure::into_operator::<E>)?;
        }
    }
    distinct.stats.account(&partition);
    let partitions = distinct.finish().map_err(Failure::into_operator::<E>)?;
    Ok((distinct.output, partitions, distinct.stats))
}
