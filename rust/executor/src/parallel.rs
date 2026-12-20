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
use crate::execute::{send_rows, unary, Run};
use crate::memory::MemoryBudget;
use crate::plan::{IndexSearch, PhysicalNode as Node, PrimaryKeySelection, PrimaryScan, ScanAccess, SortKey};
use crate::{Cursor, ExecContext, MemoryLimit, PartitionReader, ReadInterruption, Scan, StatementReader};
use scalar::{Error, EvalContext};
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{sync_channel, Receiver};
use values::{RowAccess, ScalarValue};

type Row = Vec<ScalarValue>;
type Message<E> = Result<Option<Vec<Row>>, E>;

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

fn partial<T, I, E: From<Error> + From<MemoryLimit> + From<ReadInterruption>>(
    node: &Node<T, I>, source: &mut dyn FnMut() -> Result<Option<Row>, E>,
    params: &[ScalarValue], eval: EvalContext<'_>, memory: &MemoryBudget,
    control: ExecContext<'_>, run: &mut Run<'_, E>,
) -> Result<(), E> {
    if matches!(node, Node::Scan { .. }) {
        return send_rows(Scan(source), run);
    }
    let input = node.unary_input().ok_or(Error::MissingInput)?;
    unary(node, params, eval, memory, || Ok(control.check()?), |child| {
        partial(input, source, params, eval, memory, control, child)
    }, run)
}

pub(super) fn gather<R: StatementReader>(
    input: &Node<R::Table, R::Index>, splits: &[i64], leader_end: Option<i64>, keys: &[SortKey],
    params: &[ScalarValue], reader: &R, control: ExecContext<'_>, run: &mut Run<'_, R::Error>,
) -> Result<(), R::Error> {
    let mut scan = input;
    while let Some(child) = scan.unary_input() { scan = child; }
    let Node::Scan { table, access } = scan else { return Err(Error::MissingInput.into()) };
    let slots = input.scan_slots().ok_or(Error::MissingInput)?;
    let storage = reader.prepare_selected(table, &slots)?;
    let layout = R::layout(&storage);
    let probe;
    let index = match access {
        ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Full)) => None,
        ScanAccess::Secondary { index, key: IndexSearch::Tuple(key) } if splits.is_empty() || keys.is_empty() => {
            probe = reader.prepare_index(&storage, index)?;
            Some((&probe, key))
        }
        _ => return Err(Error::MissingInput.into()),
    };
    let ordered = index.is_some();
    let snapshot = reader.snapshot(&storage, index)?;
    let mut start = match leader_end {
        None => i64::MIN,
        Some(end) if keys.is_empty() && end < splits.first().copied().unwrap_or(i64::MAX) => end + 1,
        _ => return Err(Error::InvalidProgram.into()),
    };
    let mut ranges = Vec::with_capacity(splits.len() + 1);
    for &end in splits {
        if end < start || end == i64::MAX { return Err(Error::InvalidProgram.into()); }
        ranges.push(start..=end);
        start = end + 1;
    }
    ranges.push(start..=i64::MAX);
    let count = ranges.len();
    let stop = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let mut streams = Vec::new();
        for range in ranges {
            let (send, channel) = sync_channel(0);
            streams.push(Stream { channel, batch: Vec::new().into_iter().peekable(), done: false });
            let snapshot = &snapshot;
            let stop = &stop;
            std::thread::Builder::new().name("sql-gather".into()).stack_size(4 << 20)
                .spawn_scoped(scope, move || {
                    let result: Result<(), R::Error> = scalar::with_standalone_context(|eval| {
                        let eval = EvalContext { control: control.execution(), ..eval };
                        let mut memory = MemoryBudget::new(
                            control.memory_budget_bytes() / (count + 1),
                            control.spill_limit().map(|n| n / (count as u64 + 1)),
                        );
                        memory.sort_target = control.sort_target;
                        let mut cursor = if ordered { None } else { Some(snapshot.open(range.clone())?) };
                        let mut index = if ordered { Some(snapshot.ordered(range)?) } else { None };
                        let mut source = || {
                            if stop.load(Ordering::Acquire) { return Ok(None); }
                            control.check()?;
                            if let Some(rows) = &mut index { return rows.next().transpose(); }
                            let Some(row) = cursor.as_mut().ok_or(Error::MissingInput)?.advance()? else {
                                return Ok(None);
                            };
                            Ok(Some(row.into_row_values(layout).map_err(Error::from)?))
                        };
                        partial(input, &mut source, params, eval, &memory, control, &mut |pull| {
                            while let Some(batch) = pull(NonZeroUsize::new(64).unwrap())? {
                                if send.send(Ok(Some(batch))).is_err() { break; }
                            }
                            Ok(())
                        })
                    });
                    let _ = send.send(result.map(|()| None));
                }).map_err(|_| R::worker_unavailable())?;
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
        let result = if let Some(end) = leader_end {
            let mut cursor = if ordered { None } else { Some(snapshot.open(i64::MIN..=end)?) };
            let mut index = if ordered { Some(snapshot.ordered(i64::MIN..=end)?) } else { None };
            let mut source = || {
                control.check()?;
                if let Some(rows) = &mut index { return rows.next().transpose(); }
                let Some(row) = cursor.as_mut().ok_or(Error::MissingInput)?.advance()? else { return Ok(None) };
                Ok(Some(row.into_row_values(layout).map_err(Error::from)?))
            };
            scalar::with_standalone_context(|eval| {
                let eval = EvalContext { control: control.execution(), ..eval };
                let mut memory = MemoryBudget::new(
                    control.memory_budget_bytes() / (count + 1),
                    control.spill_limit().map(|n| n / (count as u64 + 1)),
                );
                memory.sort_target = control.sort_target;
                partial(input, &mut source, params, eval, &memory, control, &mut |local| {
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
        };
        stop.store(true, Ordering::Release);
        result
    })
}
