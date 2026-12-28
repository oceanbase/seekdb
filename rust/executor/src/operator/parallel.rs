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
use crate::operator::query::{measure, unary, Run};
use crate::operator::memory::MemoryBudget;
use physical_plan::{IndexSearch, Operator as Node, PrimaryKeySelection, PrimaryScan, ScanAccess, SortKey};
use crate::operator::{Cursor, ExecContext, MemoryLimit, PartitionReader, ReadInterruption, StatementReader};
use physical_expr::{Error, EvalContext};
use std::ops::RangeInclusive;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::sync_channel;
use values::{RowAccess, ScalarValue};

type Row = Vec<ScalarValue>;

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

// Range plans only admit ascending signed keys with NULLS LAST.
fn compare_ranges(left: &[ScalarValue], right: &[ScalarValue], keys: &[SortKey]) -> Result<std::cmp::Ordering, Error> {
    for key in keys {
        let value = |row: &[ScalarValue]| -> Result<_, Error> {
            let v = row.get(key.slot.0).ok_or(Error::MissingInput)?.as_i64()?;
            Ok((v.is_none(), v))
        };
        let order = value(left)?.cmp(&value(right)?);
        if !order.is_eq() { return Ok(order); }
    }
    Ok(std::cmp::Ordering::Equal)
}

type Shards<V> = Vec<std::collections::HashMap<i64, V>>;

enum SharedHash {
    Existence(usize, Shards<()>),
    Counts(physical_expr::InputSlot, Shards<usize>),
}

fn partial<T, I, E: From<Error> + From<MemoryLimit> + From<ReadInterruption>>(
    node: &Node<T, I>,
    source: &mut dyn FnMut() -> Result<Option<Row>, E>,
    params: &[ScalarValue],
    eval: EvalContext<'_>,
    memory: &MemoryBudget,
    control: ExecContext<'_>,
    shared: Option<&SharedHash>,
    run: &mut Run<'_, E>,
) -> Result<(), E> {
    // Probe only rows that survived the worker's scan qualifications.
    if let (Some(shared), Node::Join { outer, .. }) = (shared, node) {
        let (slot, set) = match shared {
            SharedHash::Counts(slot, counts) => {
                return partial(outer, source, params, eval, memory, control, None, &mut |child| {
                    let count = |key| counts[shard(key)].get(&key).copied().unwrap_or(0);
                    let mut probe = |output: &mut Run<'_, E>| {
                        super::full_hash::probe_counts(child, *slot, control, output, count)
                    };
                    match control.metrics {
                        Some(metrics) => probe(&mut |pull| measure(node, metrics, pull, run)),
                        None => probe(run),
                    }
                });
            }
            SharedHash::Existence(slot, set) => (slot, set),
        };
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
                    if value.is_some_and(|n| set[shard(n)].contains_key(&n)) {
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
    let mut open = |run: &mut Run<'_, E>| {
        if matches!(node, Node::Scan { .. } | Node::Append { .. }) {
            // Sort cannot spill an input batch until the scan returns it.
            // Keep small rows batched and yield as soon as a large row uses
            // the worker's input allowance, including an oversize first row.
            return run(&mut |max| {
                let mut remaining = control.memory_budget_bytes() / 2;
                let mut rows = Vec::new();
                while rows.len() < max.get() {
                    let Some(row) = source()? else { break };
                    remaining = remaining.saturating_sub(crate::operator::memory::row_bytes(&row))
                        .saturating_sub(size_of::<Row>());
                    rows.push(row);
                    if remaining == 0 { break; }
                }
                Ok((!rows.is_empty()).then_some(rows))
            });
        }
        let input = node.unary_input().ok_or(Error::MissingInput)?;
        unary(
            node,
            params,
            eval,
            memory,
            control,
            || Ok(control.check()?),
            |child| partial(input, source, params, eval, memory, control, shared, child),
            run,
        )
    };
    match control.metrics {
        Some(metrics) => open(&mut |pull| measure(node, metrics, pull, run)),
        None => open(run),
    }
}

/// Return false only if the shared count build needs a serial retry,
/// before any probe rows have been read or partial counts emitted.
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
    let ranges = || worker_ranges(&planned, count);
    let leader_end = if count == 0 { Some(i64::MAX) } else { leader_end };
    let mut budget = memory.reserve();
    let mut leaf = input;
    while let Some(child) = leaf.unary_input() { leaf = child; }
    let (scan_input, shared) = match leaf {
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
            && keys.is_empty() && std::ptr::eq(input, leaf) =>
        {
            let [slot] = probe.as_slice() else {
                return Err(Error::InvalidProgram.into());
            };
            let set = build_keys(reader, table, key.0, ranges(), leader_end, control,
                budget.remaining_bytes(), input, |_| {})?.ok_or(MemoryLimit)?;
            budget.grow(set.iter().map(|s| s.capacity() * 16).sum())?;
            (outer.as_ref(), Some(SharedHash::Existence(slot.0, set)))
        }
        Node::Join { outer, .. } if keys.is_empty() => {
            let (_, slot, table, key) = leaf.counted_scans().ok_or(Error::InvalidProgram)?;
            // Separate shards can reach their next capacity well before
            // one serial table containing the same set of keys would.
            let Some(counts) = build_keys(reader, table, key.0, ranges(), leader_end, control,
                budget.remaining_bytes(), leaf, |n: &mut usize| *n += 1)? else { return Ok(false) };
            if budget.grow(counts.iter().map(|s| s.capacity() * 24).sum()).is_err() {
                return Ok(false);
            }
            (outer.as_ref(), Some(SharedHash::Counts(slot, counts)))
        }
        _ => (input, None),
    };
    let mut scan = scan_input;
    while let Some(child) = scan.unary_input() { scan = child; }
    let slots = match &shared {
        Some(SharedHash::Counts(slot, _)) => vec![slot.0],
        _ => scan_input.scan_slots().ok_or(Error::MissingInput)?,
    };
    let mut stores = Vec::new();
    let mut probe = None;
    match scan {
        Node::Scan { table, access } => {
            let storage = reader.prepare_selected(table, &slots)?;
            match access {
                ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Full)) => (),
                ScanAccess::Secondary { index, key }
                    if matches!(key, IndexSearch::Tuple(_) | IndexSearch::SignedRange { .. })
                        && (splits.is_empty() || keys.is_empty()) => {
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
    let shared = shared.as_ref();
    let worker_metrics: Vec<_> = (0..count).map(|number| participant.worker_metrics(number)).collect();
    let worker_context = |number: usize| worker_metrics[number].as_ref()
        .map_or(participant, |metrics| participant.with_metrics(metrics));
    let open = |range: std::ops::RangeInclusive<i64>, worker: Option<usize>| {
        let control = worker.map_or(participant, worker_context);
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
        for (number, range) in ranges().enumerate() {
            let (send, channel) = sync_channel(0);
            streams.push(channel);
            let open = &open;
            std::thread::Builder::new().name("sql-gather".into()).stack_size(4 << 20)
                .spawn_scoped(scope, move || {
                    let _io = io.enter();
                    let participant = worker_context(number);
                    let result = super::streams::with_context(participant, None, |eval, memory| {
                        let mut source = open(range, Some(number))?;
                        partial(input, &mut source, params, eval, memory, participant, shared,
                            &mut |pull| super::streams::publish(pull, &send))
                    });
                    let _ = send.send(result.map(|()| None));
                }).map_err(|_| R::worker_unavailable())?;
        }

        if let Some(metrics) = control.metrics {
            metrics.record_workers(owner, streams.len());
        }
        let compare = |a: &[ScalarValue], b: &[ScalarValue]| compare_ranges(a, b, keys);
        let order: Option<&super::streams::Compare<'_>> = if keys.is_empty() { None } else { Some(&compare) };
        let Some(end) = leader_end else {
            return super::streams::combine(streams, order, R::worker_unavailable, memory, control, run);
        };
        let mut source = open(i64::MIN..=end, None)?;
        super::streams::combine(streams, order, R::worker_unavailable, memory, control, &mut |workers| {
            super::streams::with_context(participant, None, |eval, memory| {
                partial(input, &mut source, params, eval, memory, participant, shared, &mut |local| {
                    let mut done = false;
                    run(&mut |max| {
                        if !done {
                            if let Some(batch) = local(max)? { return Ok(Some(batch)); }
                            done = true;
                        }
                        workers(max)
                    })
                })
            })
        })
    }).map(|()| true)
}

const SHARDS: usize = 32;
fn shard(key: i64) -> usize {
    let folded = (key as u64) ^ ((key as u64) >> 32);
    sql_types::postgres::hash_int4(folded as i32) as usize % SHARDS
}

/// Build against the pinned statement snapshot. The join barrier ends the
/// mutable phase before probe workers see the immutable key shards.
fn build_keys<R: StatementReader, V: Default + Send>(
    reader: &R,
    table: &R::Table,
    slot: usize,
    ranges: impl Iterator<Item = RangeInclusive<i64>>,
    leader_end: Option<i64>,
    control: ExecContext<'_>,
    limit: usize,
    owner: &Node<R::Table, R::Index>,
    increment: impl Fn(&mut V) + Sync,
) -> Result<Option<Shards<V>>, R::Error> {
    use std::sync::{atomic::AtomicUsize, Mutex};
    let storage = reader.prepare_selected(table, &[slot])?;
    let snapshot = reader.snapshot(&storage, None)?;
    let layout = R::layout(&storage);
    let shards = (0..SHARDS)
        .map(|_| Mutex::new(std::collections::HashMap::new()))
        .collect::<Vec<_>>();
    let bytes = AtomicUsize::new(0);
    let build = |range, control: ExecContext<'_>| -> Result<(), R::Error> {
        let source = match owner {
            Node::Join { inner: physical_plan::Inner::Query(plan), .. } => plan.root.unary_input(),
            _ => None,
        };
        let mut sample = control.metrics.and_then(|metrics| Some(Invocation::new(metrics, source?)));
        let mut cursor = snapshot.open(range, control.io_owner(source.unwrap_or(owner)))?;
        let (mut read, mut inserted) = (0, 0);
        while let Some(row) = Invocation::row(&mut sample, || cursor.advance())? {
            control.check()?;
            if bytes.load(Ordering::Relaxed) > limit { return Ok(()); }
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
            if let Some(value) = part.get_mut(&n) {
                increment(value);
                continue;
            }
            let before = part.capacity();
            part.try_reserve(1).map_err(|_| MemoryLimit)?;
            let extra = (part.capacity() - before) * (16 + size_of::<V>());
            if bytes.fetch_add(extra, Ordering::Relaxed) + extra > limit {
                return Ok(());
            }
            increment(part.entry(n).or_default());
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
        for (number, range) in ranges.enumerate() {
            workers.push(
                std::thread::Builder::new()
                    .name("sql-parallel-hash".into())
                    .stack_size(4 << 20)
                    .spawn_scoped(scope, move || {
                        let _io = io.enter();
                        let metrics = control.worker_metrics(number);
                        build(range, metrics.as_ref().map_or(control, |m| control.with_metrics(m)))
                    })
                    .map_err(|_| R::worker_unavailable())?,
            );
        }
        if let Some(end) = leader_end {
            build(i64::MIN..=end, control)?;
        }
        for worker in workers {
            worker.join().map_err(|_| R::worker_unavailable())??;
        }
        Ok(())
    })?;
    if bytes.load(Ordering::Relaxed) > limit { return Ok(None); }
    shards
        .into_iter()
        .map(|s| s.into_inner().map_err(|_| Error::InvalidProgram.into()))
        .collect::<Result<_, _>>().map(Some)
}
