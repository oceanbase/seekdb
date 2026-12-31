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

//! Run disjoint ranges of a pinned statement snapshot through Gather.
use super::memory::{MemoryBudget, Reservation};
use super::query::{column_cache, run_worker, ColumnRun, StopWorkers, Worker};
use super::{streams, ExecContext, MemoryLimit, ScanBounds, StatementReader};
use column_batch::{DataChunk, VectorCache};
use physical_expr::Error;
use physical_plan::{
    IndexSearch, Operator as Node, OperatorKind, PrimaryKeySelection, PrimaryScan, ScanAccess,
    SortKey,
};
use sql_types::RowLayout;
use std::collections::HashMap;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Mutex,
};
use values::ScalarValue;

use std::ops::RangeInclusive;

/// Combine adjacent planned ranges when fewer workers are available.
/// Keep both unbounded tails and use exactly the same split for every scan.
pub(super) fn worker_ranges(
    planned: &[RangeInclusive<i64>],
    workers: usize,
) -> impl Iterator<Item = RangeInclusive<i64>> + '_ {
    let workers = workers.min(planned.len());
    (0..workers).map(move |id| {
        let first = id * planned.len() / workers;
        let last = (id + 1) * planned.len() / workers - 1;
        *planned[first].start()..=*planned[last].end()
    })
}

// Range plans only admit ascending signed keys with NULLS LAST.
pub(super) fn compare_ranges(
    left: &[ScalarValue],
    right: &[ScalarValue],
    keys: &[SortKey],
) -> Result<std::cmp::Ordering, Error> {
    for key in keys {
        let value = |row: &[ScalarValue]| -> Result<_, Error> {
            let v = row.get(key.slot.0).ok_or(Error::MissingInput)?.as_i64()?;
            Ok((v.is_none(), v))
        };
        let order = value(left)?.cmp(&value(right)?);
        if !order.is_eq() {
            return Ok(order);
        }
    }
    Ok(std::cmp::Ordering::Equal)
}

// Every scan must honor its worker's bounds. In particular, a point or
// bitmap scan would otherwise return the same rows in every participant.
fn validate_source<T, I>(mut input: &Node<T, I>, ordered: bool, split: bool) -> Result<(), Error> {
    loop {
        match &input.kind {
            OperatorKind::Filter { input: child, .. }
            | OperatorKind::Projection { input: child, .. }
            | OperatorKind::Sort { input: child, .. }
            | OperatorKind::SetOp { input: child, .. }
            | OperatorKind::Aggregate { input: child, .. }
            | OperatorKind::Distinct { input: child, .. }
            | OperatorKind::Limit { input: child, .. } => input = child,
            OperatorKind::Scan {
                access: ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Full)),
                ..
            } => return Ok(()),
            OperatorKind::Scan {
                access:
                    ScanAccess::Secondary {
                        key: IndexSearch::Tuple(_) | IndexSearch::SignedRange { .. },
                        ..
                    },
                ..
            } if !ordered || !split => return Ok(()),
            OperatorKind::Append { children }
                if !ordered
                    && children
                        .iter()
                        .all(|child| child.forwarded_scan().is_some()) =>
            {
                return Ok(());
            }
            _ => return Err(Error::MissingInput),
        }
    }
}

pub(super) fn gather<R: StatementReader>(
    owner: &Node<R::Table, R::Index>,
    input: &Node<R::Table, R::Index>,
    splits: &[i64],
    leader_end: Option<i64>,
    keys: &[SortKey],
    params: &[ScalarValue],
    reader: &R,
    control: ExecContext<'_>,
    memory: &MemoryBudget,
    run: &mut ColumnRun<'_, R::Error>,
) -> Result<bool, R::Error> {
    let mut start = match leader_end {
        None => i64::MIN,
        Some(end) if keys.is_empty() && end < splits.first().copied().unwrap_or(i64::MAX) => end + 1,
        _ => return Err(Error::InvalidProgram.into()),
    };
    let mut planned = Vec::with_capacity(splits.len() + 1);
    for &end in splits {
        if end < start || end == i64::MAX { return Err(Error::InvalidProgram.into()); }
        planned.push(start..=end);
        start = end + 1;
    }
    planned.push(start..=i64::MAX);
    // Build and probe use the same slots in consecutive thread scopes.
    // Even a non-participating leader must cover the full scan at zero.
    let workers = control.reserve_workers(planned.len());
    let count = workers.count();
    let ranges: Vec<_> = worker_ranges(&planned, count).map(|r| (*r.start(), *r.end())).collect();
    let leader_end = if count == 0 { Some(i64::MAX) } else { leader_end };
    let mut leaf = input;
    while let Some(child) = leaf.unary_input() { leaf = child; }
    let (input, shared) = match &input.kind {
        OperatorKind::Join {
            outer,
            inner: physical_plan::Inner::Table(table),
            method:
                physical_plan::JoinMethod::Hash {
                    outer: probe,
                    inner: key,
                },
            condition,
        } if condition.output == physical_plan::JoinOutput::Semi
            && condition.predicates.is_empty()
            && !condition.lateral
            && condition.on_probes.is_empty()
            && keys.is_empty() =>
        {
            let [slot] = probe.as_slice() else {
                return Err(Error::InvalidProgram.into());
            };
            let shards = build_keys(reader, table, key.0, &ranges, leader_end, control, memory, input)?;
            (
                outer.as_ref(),
                Some(KeySet {
                    semi: Some(slot.0),
                    shards,
                }),
            )
        }
        _ if keys.is_empty() && leaf.counted_scans().is_some() => {
            let (_, _, table, key) = leaf.counted_scans().ok_or(Error::InvalidProgram)?;
            let (build, exhausted) = memory.for_inner_build();
            let shards = match build_keys(reader, table, key.0, &ranges, leader_end, control, &build, leaf) {
                Ok(shards) => shards,
                Err(_) if exhausted.load(Ordering::Relaxed) => return Ok(false),
                Err(error) => return Err(error),
            };
            (input, Some(KeySet { semi: None, shards }))
        }
        _ => (input, None),
    };
    if !shared.as_ref().is_some_and(|keys| keys.semi.is_none()) {
        validate_source(input, !keys.is_empty(), !splits.is_empty())?;
    }
    let stop = AtomicBool::new(false);
    let interrupted =
        |now| stop.load(Ordering::Acquire) || control.execution().probe_cancelled(now);
    let participant = control
        .participant(ranges.len() + 1).without_workers()
        .with_cancellation_probe(&interrupted);
    let cache = column_cache(memory);
    let measurements: Vec<_> = (0..count).map(|number| participant.worker_metrics(number)).collect();
    let execute = |range, reader, participant, run: &mut ColumnRun<'_, R::Error>| {
        run_worker(
            input,
            params,
            Worker::Range {
                range,
                shared: shared.as_ref(),
            },
            None,
            reader,
            participant,
            &cache,
            run,
        )
    };
    std::thread::scope(|scope| {
        let _stop = StopWorkers(&stop);
        let mut streams = Vec::with_capacity(ranges.len());
        let failure = Default::default();
        for (number, range) in ranges.into_iter().enumerate() {
            let open = reader.worker_reader().ok_or_else(R::worker_unavailable)?;
            let (worker, channel) = streams::channel(memory, &failure);
            let execute = &execute;
            let worker_control = measurements[number].as_ref().map_or(participant, |m| participant.with_metrics(m));
            std::thread::Builder::new()
                .name("sql-gather".into())
                .stack_size(4 << 20)
                .spawn_scoped(scope, move || {
                    worker.serve(|run| execute(range, open(), worker_control, run));
                })
                .map_err(|_| R::worker_unavailable())?;
            streams.push(channel);
        }
        if let Some(metrics) = control.metrics {
            metrics.record_workers(owner, streams.len());
        }
        if let Some(end) = leader_end {
            let open = reader.worker_reader().ok_or_else(R::worker_unavailable)?;
            return execute((i64::MIN, end), open(), participant, &mut |local| {
                streams::unordered(
                    std::mem::take(&mut streams),
                    Some(local),
                    &input.output,
                    R::worker_unavailable,
                    memory,
                    control,
                    run,
                )
            });
        }
        let compare = |a: &[ScalarValue], b: &[ScalarValue]| compare_ranges(a, b, keys);
        streams::combine(
            streams,
            &input.output,
            if keys.is_empty() {
                None
            } else {
                Some(&compare)
            },
            R::worker_unavailable,
            memory,
            &cache,
            control,
            run,
        )
    })?;
    Ok(true)
}

const SHARDS: usize = 32;

fn shard(key: i64) -> usize {
    let folded = (key as u64) ^ ((key as u64) >> 32);
    sql_types::postgres::hash_int4(folded as i32) as usize % SHARDS
}

struct KeyShard {
    keys: HashMap<i64, usize>,
    held: Reservation,
}

pub(super) struct KeySet {
    pub(super) semi: Option<usize>,
    shards: Vec<KeyShard>,
}

impl KeySet {
    pub(super) fn count(&self, key: i64) -> usize {
        self.shards[shard(key)].keys.get(&key).copied().unwrap_or(0)
    }

    // Probe only rows that survived the worker's scan qualifications.
    // The receiving account copies the selected rows once, after this step.
    pub(super) fn select(
        &self,
        batch: &mut DataChunk,
        layout: &RowLayout,
        cache: &VectorCache,
    ) -> Result<(), Error> {
        let slot = self.semi.ok_or(Error::InvalidProgram)?;
        let column = batch.columns().get(slot).ok_or(Error::MissingInput)?;
        let declaration = &layout
            .column(slot)
            .ok_or(Error::MissingInput)?
            .sql_type;
        let rows = batch
            .rows()
            .filter(batch.physical_len(), cache, |position| {
                let value = column.read(declaration, position)?.as_i64()?;
                Ok::<_, Error>(value.is_some_and(|key| self.count(key) != 0))
            })?;
        batch.select(rows).map_err(Error::from)
    }
}

/// Build against the pinned statement snapshot. The join barrier ends the
/// mutable phase before probe workers see the immutable key shards.
fn build_keys<R: StatementReader>(
    reader: &R,
    table: &R::Table,
    slot: usize,
    ranges: &[(i64, i64)],
    leader_end: Option<i64>,
    control: ExecContext<'_>,
    memory: &MemoryBudget,
    owner: &Node<R::Table, R::Index>,
) -> Result<Vec<KeyShard>, R::Error> {
    let shards = (0..SHARDS)
        .map(|_| {
            Mutex::new(KeyShard {
                keys: HashMap::new(),
                held: memory.reserve(),
            })
        })
        .collect::<Vec<_>>();
    let measurements: Vec<_> = (0..ranges.len()).map(|number| control.worker_metrics(number)).collect();
    let build = |reader: R, (first, last), control: ExecContext<'_>| -> Result<(), R::Error> {
        use super::reader::Invocation;
        let source = match &owner.kind {
            OperatorKind::Join { inner: physical_plan::Inner::Query(plan), .. } => plan.root.unary_input(),
            _ => None,
        };
        let mut sample = control.metrics.and_then(|metrics| Some(Invocation::new(metrics, source?)));
        let (mut read, mut stored) = (0, 0);
        let mut rows = reader.resume_scan(
            memory,
            table,
            Some(&[slot]),
            None,
            ScanBounds::PrimaryRange { first, last },
            None,
        )?;
        while let Some(row) = Invocation::row(&mut sample, || rows.next().transpose())? {
            control.check()?;
            read += 1;
            let Some(key) = row
                .get(slot)
                .ok_or(Error::MissingInput)?
                .as_i64()
                .map_err(Error::from)?
            else {
                continue;
            };
            let mut part = shards[shard(key)]
                .lock()
                .map_err(|_| Error::InvalidProgram)?;
            if let Some(count) = part.keys.get_mut(&key) {
                *count += 1;
                continue;
            }
            part.keys.try_reserve(1).map_err(|_| MemoryLimit)?;
            let bytes = part.keys.capacity().saturating_mul(24);
            part.held.resize(bytes)?;
            part.keys.insert(key, 1);
            stored += 1;
        }
        if let Some(metrics) = control.metrics { metrics.record_build(owner, read, Some(stored)); }
        Ok(())
    };
    std::thread::scope(|scope| -> Result<(), R::Error> {
        let mut workers = Vec::with_capacity(ranges.len());
        let build = &build;
        for (number, &range) in ranges.iter().enumerate() {
            let open = reader.worker_reader().ok_or_else(R::worker_unavailable)?;
            let worker_control = measurements[number].as_ref().map_or(control, |m| control.with_metrics(m));
            workers.push(
                std::thread::Builder::new()
                    .name("sql-parallel-hash".into())
                    .stack_size(4 << 20)
                    .spawn_scoped(scope, move || {
                        build(open(), range, worker_control)
                    })
                    .map_err(|_| R::worker_unavailable())?,
            );
        }
        if let Some(end) = leader_end {
            let open = reader.worker_reader().ok_or_else(R::worker_unavailable)?;
            build(open(), (i64::MIN, end), control)?;
        }
        for worker in workers {
            worker.join().map_err(|_| R::worker_unavailable())??;
        }
        Ok(())
    })?;
    shards
        .into_iter()
        .map(|part| part.into_inner().map_err(|_| Error::InvalidProgram.into()))
        .collect()
}
