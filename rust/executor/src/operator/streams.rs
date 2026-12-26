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

//! Leader-side delivery for both range and partition workers.

use super::memory::{row_bytes, MemoryBudget};
use super::query::{Batch, Pull, Run};
use super::{ExecContext, MemoryLimit, ReadInterruption, Reservation};
use physical_expr::Error;
use std::cmp::Ordering;
use std::sync::mpsc::Receiver;
use values::ScalarValue;

type Row = Vec<ScalarValue>;
pub(super) type Compare<'a> =
    dyn Fn(&[ScalarValue], &[ScalarValue]) -> Result<Ordering, Error> + 'a;

pub(super) fn with_context<T>(
    control: ExecContext<'_>,
    run: impl FnOnce(physical_expr::EvalContext<'_>, &MemoryBudget) -> T,
) -> T {
    let mut memory = MemoryBudget::new(control.memory_budget_bytes(), control.spill_limit());
    memory.sort_target = control.sort_target;
    physical_expr::with_standalone_context(|eval| {
        let execution = control.execution();
        run(eval.with_control(&execution), &memory)
    })
}

pub(super) fn publish<E>(
    pull: &mut Pull<'_, E>,
    tx: &std::sync::mpsc::SyncSender<Batch<E>>,
) -> Result<(), E> {
    const SIZE: std::num::NonZeroUsize = std::num::NonZeroUsize::new(64).unwrap();
    while let Some(batch) = pull(SIZE)? {
        if tx.send(Ok(Some(batch))).is_err() {
            break;
        }
    }
    Ok(())
}

struct Stream<E> {
    channel: Receiver<Batch<E>>,
    rows: std::vec::IntoIter<Row>,
    retained: Reservation,
}

impl<E: From<MemoryLimit>> Stream<E> {
    fn fill(&mut self, unavailable: fn() -> E) -> Result<bool, E> {
        while self.rows.len() == 0 {
            let Some(batch) = self.channel.recv().map_err(|_| unavailable())?? else {
                return Ok(false);
            };
            if batch.is_empty() {
                continue;
            }
            // A worker may already have released its sort reservation. Account
            // for every row held by the leader, including restored payloads.
            let slots = batch.capacity().saturating_mul(size_of::<Row>());
            let bytes = batch.iter().try_fold(slots, |n, row| {
                n.checked_add(row_bytes(row)).ok_or(MemoryLimit)
            })?;
            self.retained.resize(bytes)?;
            self.rows = batch.into_iter();
        }
        Ok(true)
    }

    fn pop(&mut self) -> Result<Row, Error> {
        let row = self.rows.next().ok_or(Error::InvalidRow)?;
        if self.rows.len() == 0 {
            self.rows = Default::default();
            self.retained.release(self.retained.bytes());
        } else {
            self.retained.release(row_bytes(&row));
        }
        Ok(row)
    }

    fn take(&mut self, max: usize) -> Result<Vec<Row>, Error> {
        if self.rows.len() <= max {
            self.retained.release(self.retained.bytes());
            Ok(std::mem::take(&mut self.rows).collect())
        } else {
            (0..max).map(|_| self.pop()).collect()
        }
    }
}

/// A fallible min-heap of worker indices. Keep rows in the received batch
/// until selected. Only the winning stream needs a refill or a new comparison.
struct Merge<'a, E> {
    streams: Vec<Stream<E>>,
    heap: Vec<usize>,
    compare: &'a Compare<'a>,
    unavailable: fn() -> E,
}

impl<E: From<Error> + From<MemoryLimit>> Merge<'_, E> {
    fn precedes(&self, a: usize, b: usize) -> Result<bool, Error> {
        let left = self.heap[a];
        let right = self.heap[b];
        let head = |i: usize| {
            self.streams[i]
                .rows
                .as_slice()
                .first()
                .ok_or(Error::InvalidRow)
        };
        Ok((self.compare)(head(left)?, head(right)?)?
            .then(left.cmp(&right))
            .is_lt())
    }

    fn sift(&mut self, mut root: usize) -> Result<(), Error> {
        while root < self.heap.len() / 2 {
            let mut child = root * 2 + 1;
            if child + 1 < self.heap.len() && self.precedes(child + 1, child)? {
                child += 1;
            }
            if !self.precedes(child, root)? {
                break;
            }
            self.heap.swap(root, child);
            root = child;
        }
        Ok(())
    }

    fn start(&mut self) -> Result<(), E> {
        for slot in 0..self.streams.len() {
            if self.streams[slot].fill(self.unavailable)? {
                self.heap.push(slot);
            }
        }
        for root in (0..self.heap.len() / 2).rev() {
            self.sift(root)?;
        }
        Ok(())
    }

    // Defer even an end-of-stream read until the caller requests another
    // row. A LIMIT must be able to drop the receivers immediately.
    fn advance(&mut self) -> Result<(), E> {
        if let Some(&winner) = self.heap.first() {
            if !self.streams[winner].fill(self.unavailable)? {
                self.heap.swap_remove(0);
            }
            self.sift(0)?;
        }
        Ok(())
    }
}

pub(super) fn combine<E: From<Error> + From<MemoryLimit> + From<ReadInterruption>>(
    channels: Vec<Receiver<Batch<E>>>,
    compare: Option<&Compare<'_>>,
    unavailable: fn() -> E,
    memory: &MemoryBudget,
    control: ExecContext<'_>,
    run: &mut Run<'_, E>,
) -> Result<(), E> {
    let streams = channels.into_iter().map(|channel| Stream {
        channel,
        rows: Default::default(),
        retained: memory.reserve(),
    });
    let Some(compare) = compare else {
        // Unordered Gather drains one worker at a time, without polling
        // exhausted workers or waiting for the next worker to produce rows.
        let mut streams = streams.peekable();
        return run(&mut |max| {
            while let Some(stream) = streams.peek_mut() {
                control.check()?;
                if stream.fill(unavailable)? {
                    return Ok(Some(stream.take(max.get())?));
                }
                streams.next();
            }
            Ok(None)
        });
    };
    let mut merge = Merge {
        heap: Vec::with_capacity(streams.len()),
        streams: streams.collect(),
        compare,
        unavailable,
    };
    let mut started = false;
    run(&mut |max| {
        let mut out = Vec::new();
        while out.len() < max.get() {
            control.check()?;
            if started {
                merge.advance()?;
            } else {
                merge.start()?;
                started = true;
            }
            let Some(&winner) = merge.heap.first() else {
                break;
            };
            out.push(merge.streams[winner].pop()?);
        }
        Ok((!out.is_empty()).then_some(out))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::num::NonZeroUsize;
    use std::sync::mpsc::channel;

    fn unavailable() -> error::Error {
        ReadInterruption::Disconnected.into()
    }

    fn worker(id: i64, values: &[i64]) -> Receiver<Batch<error::Error>> {
        let (send, receive) = channel();
        for chunk in values.chunks(2) {
            let rows = chunk
                .iter()
                .map(|&k| vec![ScalarValue::bigint(k), ScalarValue::bigint(id)]);
            send.send(Ok(Some(rows.collect()))).unwrap();
        }
        send.send(Ok(None)).unwrap();
        receive
    }

    fn compare(a: &[ScalarValue], b: &[ScalarValue]) -> Result<Ordering, Error> {
        Ok(a[0].as_i64()?.cmp(&b[0].as_i64()?))
    }

    #[test]
    fn wide_rows_behind_a_small_head_count_toward_the_budget() {
        let memory = MemoryBudget::new(4096, None);
        for ordered in [true, false] {
            let (send, receive) = channel();
            let rows = vec![
                vec![ScalarValue::bigint(1)],
                vec![
                    ScalarValue::bigint(3),
                    ScalarValue::binary(vec![0; 8192].into()),
                ],
            ];
            send.send(Ok(Some(rows))).unwrap();
            let result = combine(
                vec![receive, worker(1, &[2])],
                if ordered { Some(&compare) } else { None },
                unavailable,
                &memory,
                ExecContext::default(),
                &mut |pull| pull(NonZeroUsize::MIN).map(|_| ()),
            );
            let failure = result
                .unwrap_err()
                .downcast::<sql_error::Diagnostic>()
                .unwrap();
            assert_eq!(failure.state, sql_error::SqlState::OUT_OF_MEMORY);
            memory.reserve().grow(4096).unwrap();
        }
    }

    #[test]
    fn merge_preserves_worker_order_on_ties_across_refills_and_empty_workers() {
        let channels = vec![
            worker(0, &[1, 2, 2, 7]),
            worker(1, &[]),
            worker(2, &[1, 2, 4]),
            worker(3, &[0, 7]),
        ];
        let mut actual = Vec::new();
        combine(
            channels,
            Some(&compare),
            unavailable,
            &MemoryBudget::default(),
            ExecContext::default(),
            &mut |pull| {
                let max = NonZeroUsize::new(3).unwrap();
                while let Some(rows) = pull(max)? {
                    assert!(!rows.is_empty() && rows.len() <= max.get());
                    for row in rows {
                        actual.push((
                            row[0].as_i64().unwrap().unwrap(),
                            row[1].as_i64().unwrap().unwrap(),
                        ));
                    }
                }
                assert!(pull(max)?.is_none());
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(
            actual,
            [
                (0, 3),
                (1, 0),
                (1, 2),
                (2, 0),
                (2, 0),
                (2, 2),
                (4, 2),
                (7, 0),
                (7, 3)
            ]
        );
    }

    #[test]
    fn limit_does_not_consume_later_failure_or_retain_the_lookahead_budget() {
        let budget = MemoryBudget::new(4096, None);
        for ordered in [true, false] {
            for stop in [true, false] {
                let (send, receive) = channel();
                send.send(Ok(Some(vec![vec![ScalarValue::bigint(1)]])))
                    .unwrap();
                send.send(Err(ReadInterruption::TimedOut.into())).unwrap();
                let result = combine(
                    vec![receive, worker(1, &[2])],
                    if ordered { Some(&compare) } else { None },
                    unavailable,
                    &budget,
                    ExecContext::default(),
                    &mut |pull| {
                        let row = pull(NonZeroUsize::MIN)?.unwrap();
                        assert_eq!(row, [vec![ScalarValue::bigint(1)]]);
                        if !stop {
                            pull(NonZeroUsize::MIN)?;
                        }
                        Ok(())
                    },
                );
                if stop {
                    result.unwrap();
                } else {
                    assert_eq!(
                        result.unwrap_err().downcast::<ReadInterruption>().unwrap(),
                        ReadInterruption::TimedOut
                    );
                }
                budget.reserve().grow(4096).unwrap();
            }
        }
    }
}
