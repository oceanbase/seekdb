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

//! Hashed aggregation with disk partitions.
//!
//! Groups accumulate in one hash table until a new group would cross the
//! hash target. From then on the table is frozen: its groups keep
//! accumulating in memory, and rows for unknown keys are written whole to
//! hash partitions. After the input ends every partition is aggregated on
//! its own. A key is therefore either in memory or in exactly one
//! partition, so no group state ever has to be merged. A partition that
//! still does not fit is split on the next hash bits and read again, as
//! PostgreSQL increases its number of batches.

use std::collections::VecDeque;
use std::num::NonZeroUsize;

use physical_expr::Error;
use physical_plan::{AggregateExpr, SortKey};
use sql_types::RowLayout;
use values::ScalarValue;

use super::{tuple_hash, Group};
use crate::operator::memory::{MemoryBudget, Reservation};
use crate::operator::query::{Pull, Run};
use crate::operator::spill::{PartitionMeta, PartitionSpec, RowCodec, SpillPartition, SpilledRows};
use crate::operator::MemoryLimit;

/// Partitions written at the first level. PostgreSQL starts with four and
/// doubles; the actual count is unknown until the input ends, so a middle
/// value limits both re-reads and per-partition buffers.
const FIRST_LEVEL_PARTITIONS: usize = 16;

/// PostgreSQL's `Batches` and `Memory Usage` lines of a HashAggregate node.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct HashAggStats {
    /// Partitions the input was split into; 1 while everything stayed in
    /// memory.
    pub batches: u32,
    /// Peak bytes of the hash table and group states, in kilobytes.
    pub peak_kb: usize,
    /// Temporary-file I/O of the partitions; zero while in memory.
    pub spill: crate::operator::spill::SpillStats,
}

impl HashAggStats {
    /// Add the I/O of a partition that was read back, as the hashed
    /// operators of PostgreSQL count every batch they wrote and read.
    pub(super) fn account(&mut self, partition: &SpillPartition) {
        let run = partition.summary();
        let spill = &mut self.spill;
        spill.add(&run);
        spill.spilled = true;
    }

    /// Fold in a level that replayed one partition: its batches replace
    /// that partition, its peak competes, its I/O adds.
    pub(super) fn merge(&mut self, other: HashAggStats) {
        if other.batches > 1 {
            self.batches = self.batches.saturating_add(other.batches - 1);
        }
        self.peak_kb = self.peak_kb.max(other.peak_kb);
        self.spill.add(&other.spill);
        self.spill.spilled |= other.spill.spilled;
    }
}

type Check<'a, E> = &'a dyn Fn() -> Result<(), E>;

struct Context<'a, E> {
    keys: &'a [SortKey],
    layout: &'a RowLayout,
    exprs: &'a [AggregateExpr],
    params: &'a [ScalarValue],
    eval: physical_expr::EvalContext<'a>,
    check: Check<'a, E>,
}

/// Unordered grouped aggregates retain one transition state per key.
/// Input order within each bucket is unchanged.
#[allow(clippy::too_many_arguments)]
pub fn hash_aggregate<E: From<Error> + From<MemoryLimit>>(
    child: &mut Pull<'_, E>,
    include_total: bool,
    keys: &[SortKey],
    layout: &RowLayout,
    exprs: &[AggregateExpr],
    params: &[ScalarValue],
    eval: physical_expr::EvalContext<'_>,
    check: Check<'_, E>,
    budget: &MemoryBudget,
    run: &mut Run<'_, E>,
    record: &dyn Fn(HashAggStats),
) -> Result<(), E> {
    let context = Context {
        keys,
        layout,
        exprs,
        params,
        eval,
        check,
    };
    let mut state = Hashed::new(include_total, budget, &context)?;
    run(&mut |max| state.next(child, max, &context))?;
    record(state.stats());
    Ok(())
}

struct Hashed<'a, E> {
    budget: &'a MemoryBudget,
    // Groups that fit in memory. Taken once the input ends; the partitions
    // aggregate into tables of their own.
    groups: Option<tuple_hash::Table<Group>>,
    spilled: Option<SpilledRows>,
    // The grand total of a rollup, finished with no grouping keys so that
    // `GROUPING()` reports every key as omitted.
    total: Option<Group>,
    // Memory of the aggregate states themselves.
    payload: Reservation,
    input_done: bool,
    output: VecDeque<Group>,
    partitions: VecDeque<(SpillPartition, PartitionMeta, PartitionSpec)>,
    stats: HashAggStats,
    _marker: std::marker::PhantomData<E>,
}

impl<'a, E: From<Error> + From<MemoryLimit>> Hashed<'a, E> {
    fn new(
        include_total: bool,
        budget: &'a MemoryBudget,
        context: &Context<'_, E>,
    ) -> Result<Self, MemoryLimit> {
        let mut payload = budget.reserve();
        // A rollup with one nonempty set advances its grand total in the
        // same pass, even when the input is empty or a group key is NULL.
        let total = if include_total {
            let group = Group::new(&[], &[], context.exprs).map_err(|_| MemoryLimit)?;
            payload.grow(group.bytes())?;
            Some(group)
        } else {
            None
        };
        Ok(Self {
            budget,
            groups: Some(tuple_hash::Table::new(budget)),
            spilled: None,
            total,
            payload,
            input_done: false,
            output: VecDeque::new(),
            partitions: VecDeque::new(),
            stats: HashAggStats {
                batches: 1,
                peak_kb: 0,
                spill: Default::default(),
            },
            _marker: std::marker::PhantomData,
        })
    }

    fn stats(&self) -> HashAggStats {
        self.stats
    }

    /// Peak of the hash table, the live group states and the groups waiting
    /// to be emitted, in kilobytes. A finished group releases its state.
    fn measure(&mut self) {
        let bytes = self.payload.bytes()
            + self.groups.as_ref().map_or(0, |groups| groups.bytes())
            + self.output.iter().map(Group::bytes).sum::<usize>();
        self.stats.peak_kb = self.stats.peak_kb.max(bytes.div_ceil(1024));
    }

    /// Whether the table and the live states together cross the hash
    /// target. PostgreSQL checks the same two amounts while accumulating.
    fn over_target(&self) -> bool {
        let Some(target) = self.budget.hash_target else {
            return false;
        };
        let used = self
            .payload
            .bytes()
            .saturating_add(self.groups.as_ref().map_or(0, |groups| groups.bytes()));
        used > target
    }

    fn ingest(&mut self, row: &[ScalarValue], context: &Context<'_, E>) -> Result<(), E> {
        let (hash, found) = self
            .groups
            .as_mut()
            .ok_or(Error::InvalidProgram)?
            .lookup::<E>(row, context.layout, context.keys)?;
        let mut in_memory = found.is_some();
        if let Some(index) = found {
            self.groups
                .as_mut()
                .ok_or(Error::InvalidProgram)?
                .at(index)?
                .accumulate::<E>(
                    row,
                    context.exprs,
                    context.layout,
                    context.eval,
                    &mut self.payload,
                )?;
        } else if self.spilled.is_none() {
            let group = Group::new(row, context.keys, context.exprs)?;
            let bytes = group.bytes();
            let groups = self.groups.as_mut().ok_or(Error::InvalidProgram)?;
            if !groups.exceeds_target(bytes) {
                // Only the statement limit refuses a new group. Any other
                // failure is a programming error, not a reason to spill.
                if let Ok(group) = groups.insert_absent(group, bytes) {
                    group.accumulate::<E>(
                        row,
                        context.exprs,
                        context.layout,
                        context.eval,
                        &mut self.payload,
                    )?;
                    in_memory = true;
                }
            }
            if !in_memory {
                self.switch(context.layout)?;
            }
        }
        // Known keys keep accumulating in the frozen table. Their states
        // can still outgrow the target; from then on every new key spills.
        if self.spilled.is_none() && self.over_target() {
            self.switch(context.layout)?;
        }
        self.measure();
        if !in_memory {
            self.spilled
                .as_mut()
                .ok_or(Error::InvalidProgram)?
                .write(row, hash)?;
        }
        if let Some(total) = &mut self.total {
            total.accumulate::<E>(
                row,
                context.exprs,
                context.layout,
                context.eval,
                &mut self.payload,
            )?;
        }
        Ok(())
    }

    /// Freeze the in-memory table and start writing unknown keys to disk.
    fn switch(&mut self, layout: &RowLayout) -> Result<(), E> {
        let (Some(store), Some(quota)) =
            (self.budget.spill_store.as_ref(), self.budget.spill.as_ref())
        else {
            return Err(MemoryLimit.into());
        };
        let spec = PartitionSpec::new(FIRST_LEVEL_PARTITIONS);
        self.spilled = Some(SpilledRows::open(store, quota, layout, spec)?);
        self.stats.batches = spec.count() as u32;
        Ok(())
    }

    fn next(
        &mut self,
        child: &mut Pull<'_, E>,
        max: NonZeroUsize,
        context: &Context<'_, E>,
    ) -> Result<Option<Vec<Vec<ScalarValue>>>, E> {
        let mut out = Vec::new();
        loop {
            while let Some(group) = self.output.pop_front() {
                (context.check)()?;
                out.push(group.finish(
                    &mut self.payload,
                    context.params,
                    context.eval,
                    context.keys,
                    context.exprs,
                    context.layout,
                    context.check,
                )?);
                if out.len() == max.get() {
                    return Ok(Some(out));
                }
            }
            if !self.input_done {
                let Some(batch) = child(max)? else {
                    self.input_done = true;
                    if let Some(spilled) = self.spilled.take() {
                        self.partitions.extend(spilled.into_partitions()?);
                    }
                    if let Some(groups) = self.groups.take() {
                        self.output.extend(groups.into_groups());
                        self.measure();
                    }
                    continue;
                };
                for row in batch {
                    (context.check)()?;
                    self.ingest(&row, context)?;
                }
                continue;
            }
            if let Some((partition, meta, spec)) = self.partitions.pop_front() {
                if meta.rows != 0 {
                    self.aggregate_partition(partition, spec, context)?;
                }
                continue;
            }
            // The rollup's grand total is one more group with every key
            // omitted, so it is finished with no grouping keys.
            if let Some(total) = self.total.take() {
                (context.check)()?;
                out.push(total.finish(
                    &mut self.payload,
                    context.params,
                    context.eval,
                    &[],
                    context.exprs,
                    context.layout,
                    context.check,
                )?);
                if out.len() == max.get() {
                    return Ok(Some(out));
                }
                continue;
            }
            return Ok((!out.is_empty()).then_some(out));
        }
    }

    /// Add a finished partition's I/O to the statement counters.
    fn account(&mut self, partition: &SpillPartition) {
        self.stats.account(partition);
    }

    /// Aggregate one spilled partition on its own. If its groups do not fit
    /// either, the partial table is dropped and the partition is read again
    /// into sub-partitions; the file is intact, so nothing is lost.
    fn aggregate_partition(
        &mut self,
        mut partition: SpillPartition,
        spec: PartitionSpec,
        context: &Context<'_, E>,
    ) -> Result<(), E> {
        let codec = RowCodec::new(context.layout.clone());
        let mut groups: tuple_hash::Table<Group> = tuple_hash::Table::new(self.budget);
        // The states this table charges are released when it is dropped
        // without emitting: the partition is then split, not aggregated.
        let base = self.payload.bytes();
        let target = self.budget.hash_target;
        let over = |groups: &tuple_hash::Table<Group>, payload: &Reservation| {
            target.is_some_and(|target| {
                groups
                    .bytes()
                    .saturating_add(payload.bytes().saturating_sub(base))
                    > target
            })
        };
        let mut overflow = false;
        {
            let mut reader = partition.reader()?;
            while let Some(row) = reader.next_row(&codec)? {
                (context.check)()?;
                let (_, found) = groups.lookup::<E>(&row, context.layout, context.keys)?;
                if let Some(index) = found {
                    groups.at(index)?.accumulate::<E>(
                        &row,
                        context.exprs,
                        context.layout,
                        context.eval,
                        &mut self.payload,
                    )?;
                    if over(&groups, &self.payload) {
                        overflow = true;
                        break;
                    }
                    continue;
                }
                let group = Group::new(&row, context.keys, context.exprs)?;
                let bytes = group.bytes();
                if groups.exceeds_target(bytes) || over(&groups, &self.payload) {
                    overflow = true;
                    break;
                }
                match groups.insert_absent(group, bytes) {
                    Ok(group) => group.accumulate::<E>(
                        &row,
                        context.exprs,
                        context.layout,
                        context.eval,
                        &mut self.payload,
                    )?,
                    Err(MemoryLimit) => {
                        overflow = true;
                        break;
                    }
                }
            }
        }
        self.account(&partition);
        if !overflow {
            self.output.extend(groups.into_groups());
            self.measure();
            return Ok(());
        }
        drop(groups);
        self.payload.resize(base)?;
        let Some(next) = spec.split() else {
            return Err(MemoryLimit.into());
        };
        let (Some(store), Some(quota)) =
            (self.budget.spill_store.as_ref(), self.budget.spill.as_ref())
        else {
            return Err(MemoryLimit.into());
        };
        let mut spilled = SpilledRows::open(store, quota, context.layout, next)?;
        {
            let mut reader = partition.reader()?;
            while let Some(row) = reader.next_row(&codec)? {
                (context.check)()?;
                let hash = tuple_hash::key_hash(&row, context.layout, context.keys)?;
                spilled.write(&row, hash)?;
            }
        }
        // A split that lands every row in one sub-partition only means this
        // level's bits do not separate them; the next level uses other bits.
        // Only an exhausted hash (all keys sharing all 32 bits) stops here.
        // Like PostgreSQL's batch count, every sub-partition counts, empty
        // or not: the input was divided into that many batches.
        let partitions = spilled.into_partitions()?;
        self.stats.batches = self
            .stats
            .batches
            .saturating_add(partitions.len().saturating_sub(1) as u32);
        self.partitions.extend(partitions);
        Ok(())
    }
}
