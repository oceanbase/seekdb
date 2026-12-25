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

//! Stream unary plans from pinned worker cursors into Gather or Gather Merge.
use crate::operator::query::{measure, send_rows, unary, Run};
use crate::operator::memory::MemoryBudget;
use physical_plan::{IndexSearch, Operator as Node, PrimaryKeySelection, PrimaryScan, ScanAccess, SortKey};
use crate::operator::{Cursor, ExecContext, MemoryLimit, PartitionReader, ReadInterruption, Scan, StatementReader};
use physical_expr::{Error, EvalContext};
use std::num::NonZeroUsize;
use std::ops::RangeInclusive;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{sync_channel, Receiver};
use values::{RowAccess, ScalarValue};

type Row = Vec<ScalarValue>;
type Message<E> = Result<Option<Vec<Row>>, E>;

use crate::operator::reader::{IndexIo, Invocation, WorkerIo};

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

struct Stream<E> {
    channel: Receiver<Message<E>>,
    batch: std::iter::Peekable<std::vec::IntoIter<Row>>,
    done: bool,
}

impl<E> Stream<E> {
    fn head(&mut self, unavailable: fn() -> E) -> Result<Option<&Row>, E> {
        while !self.done && self.batch.len() == 0 {
            match self.channel.recv().map_err(|_| unavailable())?? {
                None => self.done = true,
                Some(rows) => self.batch = rows.into_iter().peekable(),
            }
        }
        Ok(self.batch.peek())
    }
}

// The planner only admits ascending signed keys with NULLS LAST.
fn precedes(left: &Row, right: &Row, keys: &[SortKey]) -> Result<bool, Error> {
    for key in keys {
        let value = |row: &Row| -> Result<_, Error> {
            let v = row.get(key.slot.0).ok_or(Error::MissingInput)?.as_i64()?;
            Ok((v.is_none(), v))
        };
        let order = value(left)?.cmp(&value(right)?);
        if !order.is_eq() { return Ok(order.is_lt()); }
    }
    Ok(false)
}

type KeySet = (usize, Vec<std::collections::HashSet<i64>>);

fn partial<T, I, E: From<Error> + From<MemoryLimit> + From<ReadInterruption>>(
    node: &Node<T, I>,
    source: &mut dyn FnMut() -> Result<Option<Row>, E>,
    params: &[ScalarValue],
    eval: EvalContext<'_>,
    memory: &MemoryBudget,
    control: ExecContext<'_>,
    semi: Option<&KeySet>,
    run: &mut Run<'_, E>,
) -> Result<(), E> {
    // Probe only rows that survived the worker's scan qualifications.
    if let Some((slot, set)) = semi {
        let Node::Join { outer, .. } = node else { return Err(Error::InvalidProgram.into()) };
        return partial(outer, source, params, eval, memory, control, None, &mut |child| {
            let mut pull = |limit| loop {
                control.check()?;
                let Some(rows) = child(limit)? else { return Ok(None) };
                let mut matches = Vec::new();
                for row in rows {
                    let value = row
                        .get(*slot)
                        .ok_or(Error::MissingInput)?
                        .as_i64()
                        .map_err(Error::from)?;
                    if value.is_some_and(|n| set[shard(n)].contains(&n)) {
                        matches.push(row);
                    }
                }
                if !matches.is_empty() {
                    return Ok(Some(matches));
                }
            };
            match control.metrics {
                Some(metrics) => measure(node, metrics, &mut pull, run),
                None => run(&mut pull),
            }
        });
    }
    let open = |run: &mut Run<'_, E>| {
        if matches!(node, Node::Scan { .. } | Node::Append { .. }) {
            return send_rows(Scan(source), run);
        }
        let input = node.unary_input().ok_or(Error::MissingInput)?;
        unary(
            node,
            params,
            eval,
            memory,
            control,
            || Ok(control.check()?),
            |child| partial(input, source, params, eval, memory, control, None, child),
            run,
        )
    };
    match control.metrics {
        Some(metrics) => open(&mut |pull| measure(node, metrics, pull, run)),
        None => open(run),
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
    run: &mut Run<'_, R::Error>,
) -> Result<(), R::Error> {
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
    let ranges = || worker_ranges(&planned, count);
    let leader_end = if count == 0 { Some(i64::MAX) } else { leader_end };
    let mut budget = memory.reserve();
    let (scan_input, semi) = match input {
        Node::Join {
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
            let set = build_keys(reader, table, key.0, ranges(), leader_end, control, input)?;
            budget.grow(set.iter().map(|s| s.capacity() * 16).sum())?;
            (outer.as_ref(), Some((slot.0, set)))
        }
        _ => (input, None),
    };
    let mut scan = scan_input;
    while let Some(child) = scan.unary_input() { scan = child; }
    let slots = scan_input.scan_slots().ok_or(Error::MissingInput)?;
    let mut stores = Vec::new();
    let mut probe = None;
    match scan {
        Node::Scan { table, access } => {
            let storage = reader.prepare_selected(table, &slots)?;
            match access {
                ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Full)) => (),
                ScanAccess::Secondary { index, key: IndexSearch::Tuple(key) } if splits.is_empty() || keys.is_empty() => {
                    let mut io = R::index_io(control.io_owner(scan));
                    probe = Some((io.read(|| reader.prepare_index(&storage, index))?, key));
                }
                _ => return Err(Error::MissingInput.into()),
            }
            stores.push((storage, None));
        }
        Node::Append { children } if keys.is_empty() => {
            for child in children {
                let (table, mapping) = child.forwarded_scan().ok_or(Error::MissingInput)?;
                let selected = slots.iter().map(|&i| mapping.get(i).copied().ok_or(Error::MissingInput))
                    .collect::<Result<Vec<_>, _>>()?;
                stores.push((reader.prepare_selected(table, &selected)?, Some((mapping, child))));
            }
        }
        _ => return Err(Error::MissingInput.into()),
    }
    let ordered = probe.is_some();
    let mut branches = Vec::new();
    for (storage, mapping) in &stores {
        let index = probe.as_ref().map(|(index, key)| (index, *key));
        let projection = mapping.as_ref().map(|(columns, child)| (columns.as_slice(), *child));
        branches.push((reader.snapshot(storage, index)?, R::layout(storage), projection));
    }
    let stop = AtomicBool::new(false);
    let interrupted = |now| stop.load(Ordering::Acquire) || control.execution().probe_cancelled(now);
    let participant = control.participant(count + 1).with_cancellation_probe(&interrupted);
    // Each participant visits its slice of every branch using the
    // statement's pinned snapshots. Keep at most one heap cursor open.
    let semi = semi.as_ref();
    let open = |range: std::ops::RangeInclusive<i64>| {
        let mut arms = branches.iter();
        let stop = &stop;
        let mut active = None;
        let mut index = if ordered {
            let mut io = R::index_io(control.io_owner(scan));
            let rows = io.read(|| branches[0].0.ordered(range.clone()))?;
            Some((rows, io))
        } else { None };
        Ok::<_, R::Error>(move || -> Result<Option<Row>, R::Error> {
            if stop.load(Ordering::Acquire) { return Ok(None); }
            control.check()?;
            if let Some((rows, io)) = &mut index {
                return io.read(|| rows.next().transpose());
            }
            loop {
                if active.is_none() {
                    let Some((snapshot, layout, mapping)) = arms.next() else { return Ok(None) };
                    let source = mapping.as_ref().and_then(|(_, branch)| branch.unary_input()).unwrap_or(scan);
                    let cursor = snapshot.open(range.clone(), control.io_owner(source))?;
                    let mapped = mapping.map(|(columns, branch)| {
                        let read = control.metrics.and_then(|metrics| {
                            // forwarded_scan validated Projection -> Scan.
                            Some(Invocation::new(metrics, branch.unary_input()?))
                        });
                        (columns, read)
                    });
                    active = Some((cursor, *layout, mapped));
                }
                let (cursor, layout, mapping) = active.as_mut().ok_or(Error::MissingInput)?;
                let next = match mapping {
                    Some((_, read)) => Invocation::row(read, || cursor.advance()),
                    None => cursor.advance(),
                };
                let Some(row) = next? else {
                    active = None;
                    continue;
                };
                let values = row.into_row_values(layout).map_err(Error::from)?;
                if let Some((columns, _)) = mapping {
                    let row = columns.iter().map(|&i| values.get(i).cloned().ok_or(Error::MissingInput))
                        .collect::<Result<Row, _>>()?;
                    return Ok(Some(row));
                }
                return Ok(Some(values));
            }
        })
    };
    let io = R::worker_io();
    std::thread::scope(|scope| {
        let io = &io;
        let _stop = crate::operator::query::StopWorkers(&stop);
        let mut streams = Vec::new();
        for range in ranges() {
            let (send, channel) = sync_channel(0);
            streams.push(Stream { channel, batch: Vec::new().into_iter().peekable(), done: false });
            let open = &open;
            std::thread::Builder::new().name("sql-gather".into()).stack_size(4 << 20)
                .spawn_scoped(scope, move || {
                    let _io = io.enter();
                    let result: Result<(), R::Error> = physical_expr::with_standalone_context(|eval| {
                        let control = participant;
                        let execution = control.execution();
                        let eval = eval.with_control(&execution);
                        let memory = MemoryBudget::from_context(control);
                        let mut source = open(range)?;
                        partial(input, &mut source, params, eval, &memory, control, semi, &mut |pull| {
                            while let Some(batch) = pull(NonZeroUsize::new(64).unwrap())? {
                                if send.send(Ok(Some(batch))).is_err() { break; }
                            }
                            Ok(())
                        })
                    });
                    let _ = send.send(result.map(|()| None));
                }).map_err(|_| R::worker_unavailable())?;
        }

        if let Some(metrics) = control.metrics {
            metrics.record_workers(owner, streams.len());
        }
        // Retain only the current batch per worker. Closing the receivers
        // releases blocked sends when the parent reaches LIMIT or errors out.
        let mut next = || {
            control.check()?;
            let mut best = None;
            for (i, stream) in streams.iter_mut().enumerate() {
                if let Some(row) = stream.head(R::worker_unavailable)? {
                    if let Some((_, prev)) = best {
                        if !precedes(row, prev, keys)? { continue; }
                    }
                    best = Some((i, row));
                    if keys.is_empty() { break; }
                }
            }
            let Some((slot, _)) = best else { return Ok(None); };
            Ok(streams[slot].batch.next())
        };
        if let Some(end) = leader_end {
            let mut source = open(i64::MIN..=end)?;
            physical_expr::with_standalone_context(|eval| {
                let control = participant;
                let execution = control.execution();
                let eval = eval.with_control(&execution);
                let memory = MemoryBudget::from_context(control);
                partial(input, &mut source, params, eval, &memory, control, semi, &mut |local| {
                    let mut done = false;
                    run(&mut |max| {
                        if !done {
                            if let Some(batch) = local(max)? { return Ok(Some(batch)); }
                            done = true;
                        }
                        let mut batch = Vec::new();
                        while batch.len() < max.get() {
                            let Some(row) = next()? else { break };
                            batch.push(row);
                        }
                        Ok((!batch.is_empty()).then_some(batch))
                    })
                })
            })
        } else {
            send_rows(Scan(next), run)
        }
    })
}

const SHARDS: usize = 32;
fn shard(key: i64) -> usize {
    let folded = (key as u64) ^ ((key as u64) >> 32);
    sql_types::postgres::hash_int4(folded as i32) as usize % SHARDS
}

/// Build against the pinned statement snapshot. The join barrier ends the
/// mutable phase before probe workers see the immutable key shards.
fn build_keys<R: StatementReader>(
    reader: &R,
    table: &R::Table,
    slot: usize,
    ranges: impl Iterator<Item = RangeInclusive<i64>>,
    leader_end: Option<i64>,
    control: ExecContext<'_>,
    owner: &Node<R::Table, R::Index>,
) -> Result<Vec<std::collections::HashSet<i64>>, R::Error> {
    use std::sync::{atomic::AtomicUsize, Mutex};
    let storage = reader.prepare_selected(table, &[slot])?;
    let snapshot = reader.snapshot(&storage, None)?;
    let layout = R::layout(&storage);
    let shards = (0..SHARDS)
        .map(|_| Mutex::new(std::collections::HashSet::new()))
        .collect::<Vec<_>>();
    let bytes = AtomicUsize::new(0);
    let build = |range| -> Result<(), R::Error> {
        let mut cursor = snapshot.open(range, control.io_owner(owner))?;
        let (mut read, mut inserted) = (0, 0);
        while let Some(row) = cursor.advance()? {
            control.check()?;
            read += 1;
            let values = row.into_row_values(layout).map_err(Error::from)?;
            let Some(n) = values
                .get(slot)
                .ok_or(Error::MissingInput)?
                .as_i64()
                .map_err(Error::from)?
            else {
                continue;
            };
            let mut part = shards[shard(n)].lock().map_err(|_| Error::InvalidProgram)?;
            if part.contains(&n) {
                continue;
            }
            let before = part.capacity();
            part.try_reserve(1).map_err(|_| MemoryLimit)?;
            let extra = (part.capacity() - before) * 16;
            if bytes.fetch_add(extra, Ordering::Relaxed) + extra > control.memory_budget_bytes() {
                return Err(MemoryLimit.into());
            }
            part.insert(n);
            inserted += 1;
        }
        if let Some(metrics) = control.metrics {
            metrics.record_build(owner, read, Some(inserted));
        }
        Ok(())
    };
    let io = R::worker_io();
    std::thread::scope(|scope| -> Result<(), R::Error> {
        let io = &io;
        let mut workers = Vec::new();
        let build = &build;
        for range in ranges {
            workers.push(
                std::thread::Builder::new()
                    .name("sql-parallel-hash".into())
                    .stack_size(4 << 20)
                    .spawn_scoped(scope, move || {
                        let _io = io.enter();
                        build(range)
                    })
                    .map_err(|_| R::worker_unavailable())?,
            );
        }
        if let Some(end) = leader_end {
            build(i64::MIN..=end)?;
        }
        for worker in workers {
            worker.join().map_err(|_| R::worker_unavailable())??;
        }
        Ok(())
    })?;
    shards
        .into_iter()
        .map(|s| s.into_inner().map_err(|_| Error::InvalidProgram.into()))
        .collect()
}
