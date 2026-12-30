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
use std::collections::HashSet;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Mutex,
};
use values::ScalarValue;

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
                        key: IndexSearch::Tuple(_),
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
) -> Result<(), R::Error> {
    let mut first = match leader_end {
        None => i64::MIN,
        Some(last) if keys.is_empty() => last.checked_add(1).ok_or(Error::InvalidProgram)?,
        _ => return Err(Error::InvalidProgram.into()),
    };
    let mut ranges = Vec::with_capacity(splits.len() + 1);
    for &last in splits {
        if last < first {
            return Err(Error::InvalidProgram.into());
        }
        ranges.push((first, last));
        first = last.checked_add(1).ok_or(Error::InvalidProgram)?;
    }
    ranges.push((first, i64::MAX));
    let (input, semi) = match &input.kind {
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
            let shards = build_keys(reader, table, key.0, &ranges, leader_end, control, memory)?;
            (
                outer.as_ref(),
                Some(KeySet {
                    slot: slot.0,
                    shards,
                }),
            )
        }
        _ => (input, None),
    };
    validate_source(input, !keys.is_empty(), !splits.is_empty())?;
    let stop = AtomicBool::new(false);
    let interrupted =
        |now| stop.load(Ordering::Acquire) || control.execution().probe_cancelled(now);
    let participant = control
        .participant(ranges.len() + 1)
        .with_cancellation_probe(&interrupted);
    let cache = column_cache(memory);
    let execute = |range, reader, run: &mut ColumnRun<'_, R::Error>| {
        run_worker(
            input,
            params,
            Worker::Range {
                range,
                semi: semi.as_ref(),
            },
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
        for range in ranges {
            let open = reader.worker_reader().ok_or_else(R::worker_unavailable)?;
            let (worker, channel) = streams::channel(memory, &failure);
            let execute = &execute;
            std::thread::Builder::new()
                .name("sql-gather".into())
                .stack_size(4 << 20)
                .spawn_scoped(scope, move || {
                    worker.serve(|run| execute(range, open(), run));
                })
                .map_err(|_| R::worker_unavailable())?;
            streams.push(channel);
        }
        if let Some(metrics) = control.metrics {
            metrics.record_workers(owner, streams.len());
        }
        if let Some(end) = leader_end {
            let open = reader.worker_reader().ok_or_else(R::worker_unavailable)?;
            return execute((i64::MIN, end), open(), &mut |local| {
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
    })
}

const SHARDS: usize = 32;

fn shard(key: i64) -> usize {
    let folded = (key as u64) ^ ((key as u64) >> 32);
    sql_types::postgres::hash_int4(folded as i32) as usize % SHARDS
}

struct KeyShard {
    keys: HashSet<i64>,
    held: Reservation,
}

pub(super) struct KeySet {
    slot: usize,
    shards: Vec<KeyShard>,
}

impl KeySet {
    // Probe only rows that survived the worker's scan qualifications.
    // The receiving account copies the selected rows once, after this step.
    pub(super) fn select(
        &self,
        batch: &mut DataChunk,
        layout: &RowLayout,
        cache: &VectorCache,
    ) -> Result<(), Error> {
        let column = batch.columns().get(self.slot).ok_or(Error::MissingInput)?;
        let declaration = &layout
            .column(self.slot)
            .ok_or(Error::MissingInput)?
            .sql_type;
        let rows = batch
            .rows()
            .filter(batch.physical_len(), cache, |position| {
                let value = column.read(declaration, position)?.as_i64()?;
                Ok::<_, Error>(value.is_some_and(|key| self.shards[shard(key)].keys.contains(&key)))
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
) -> Result<Vec<KeyShard>, R::Error> {
    let shards = (0..SHARDS)
        .map(|_| {
            Mutex::new(KeyShard {
                keys: HashSet::new(),
                held: memory.reserve(),
            })
        })
        .collect::<Vec<_>>();
    let build = |reader: R, (first, last)| -> Result<(), R::Error> {
        let rows = reader.resume_scan(
            memory,
            table,
            Some(&[slot]),
            None,
            ScanBounds::PrimaryRange { first, last },
            None,
        )?;
        for row in rows {
            control.check()?;
            let Some(key) = row?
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
            if part.keys.contains(&key) {
                continue;
            }
            part.keys.try_reserve(1).map_err(|_| MemoryLimit)?;
            let bytes = part.keys.capacity().saturating_mul(16);
            part.held.resize(bytes)?;
            part.keys.insert(key);
        }
        Ok(())
    };
    std::thread::scope(|scope| -> Result<(), R::Error> {
        let mut workers = Vec::with_capacity(ranges.len());
        let build = &build;
        for &range in ranges {
            let open = reader.worker_reader().ok_or_else(R::worker_unavailable)?;
            workers.push(
                std::thread::Builder::new()
                    .name("sql-parallel-hash".into())
                    .stack_size(4 << 20)
                    .spawn_scoped(scope, move || build(open(), range))
                    .map_err(|_| R::worker_unavailable())?,
            );
        }
        if let Some(end) = leader_end {
            let open = reader.worker_reader().ok_or_else(R::worker_unavailable)?;
            build(open(), (i64::MIN, end))?;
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
