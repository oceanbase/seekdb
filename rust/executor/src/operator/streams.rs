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

//! A worker may produce only in response to positive demand. The
//! receiver's account owns all buffers crossing this execution scope.

use super::memory::MemoryBudget;
use super::query::{columnar::Columns, ColumnRun, PullResult};
use super::sort::{MergeInput, SortEntry};
use super::{ExecContext, MemoryLimit, ReadInterruption};
use column_batch::{DataChunk, RowSet, VectorCache};
use physical_expr::Error;
use sql_types::RowLayout;
use std::cmp::Ordering;
use std::num::NonZeroUsize;
use std::sync::{
    mpsc::{sync_channel, Receiver, RecvTimeoutError, SyncSender},
    Arc, Mutex,
};

pub(super) type Compare<'a> = dyn Fn(SortEntry<'_>, SortEntry<'_>) -> Result<Ordering, Error> + 'a;

pub(super) fn with_context<T>(
    control: ExecContext<'_>,
    budget: Option<MemoryBudget>,
    run: impl FnOnce(physical_expr::EvalContext<'_>, &MemoryBudget) -> T,
) -> T {
    let memory = budget.unwrap_or_else(|| MemoryBudget::from_context(control));
    physical_expr::with_standalone_context(|eval| {
        let execution = control.execution();
        run(eval.with_control(&execution), &memory)
    })
}

enum Reply {
    Data(DataChunk),
    End,
    Failed,
}

// Keep the first actual worker failure. A waiting merge may be polling
// a different stream from the one which reported it.
type Failure<E> = Arc<Mutex<Option<E>>>;

pub(super) struct Worker<E> {
    requests: Receiver<NonZeroUsize>,
    replies: SyncSender<Reply>,
    failure: Failure<E>,
}

pub(super) struct Stream<E> {
    demand: SyncSender<NonZeroUsize>,
    replies: Receiver<Reply>,
    failure: Failure<E>,
    input: MergeInput,
}

pub(super) fn channel<E>(memory: &MemoryBudget, failure: &Failure<E>) -> (Worker<E>, Stream<E>) {
    let (demand, requests) = sync_channel(1);
    let (send, replies) = sync_channel(1);
    (
        Worker {
            requests,
            replies: send,
            failure: failure.clone(),
        },
        Stream {
            demand,
            replies,
            failure: failure.clone(),
            input: MergeInput::new(memory),
        },
    )
}

impl<E: From<Error>> Worker<E> {
    pub(super) fn serve(self, open: impl FnOnce(&mut ColumnRun<'_, E>) -> Result<(), E>) {
        let Ok(mut max) = self.requests.recv() else {
            return;
        };
        let result = open(&mut |pull| loop {
            let mut batch = DataChunk::default();
            if pull(max, &mut batch)? == PullResult::End {
                return Ok(());
            }
            // run_worker copies selected values into a dense reply in the
            // receiving account. Both merge and unordered use physical offsets.
            if !matches!(batch.rows(), RowSet::All)
                || !(1..=max.get()).contains(&batch.physical_len())
            {
                return Err(Error::InvalidRow.into());
            }
            if self.replies.send(Reply::Data(batch)).is_err() {
                return Ok(());
            }
            let Ok(request) = self.requests.recv() else {
                return Ok(());
            };
            max = request;
        });
        let message = match result {
            Ok(()) => Reply::End,
            Err(error) => {
                self.failure
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get_or_insert(error);
                Reply::Failed
            }
        };
        let _ = self.replies.send(message);
    }
}

impl<E: From<Error> + From<MemoryLimit> + From<ReadInterruption>> Stream<E> {
    fn request(&self, max: NonZeroUsize) {
        // A failed worker may have queued its error and dropped the request
        // receiver before the leader arrives. Always read that error.
        let _ = self.demand.send(max);
    }

    fn receive(&mut self, control: ExecContext<'_>, unavailable: fn() -> E) -> Result<bool, E> {
        loop {
            if let Some(error) = self
                .failure
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take()
            {
                return Err(error);
            }
            control.check()?;
            match self
                .replies
                .recv_timeout(std::time::Duration::from_millis(20))
            {
                Ok(Reply::Data(batch)) => {
                    self.input.batch = batch;
                    self.input.offset = 0;
                    return Ok(true);
                }
                Ok(Reply::End) => return Ok(false),
                Ok(Reply::Failed) | Err(RecvTimeoutError::Disconnected) => {
                    return Err(self
                        .failure
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .take()
                        .unwrap_or_else(unavailable));
                }
                Err(RecvTimeoutError::Timeout) => continue,
            }
        }
    }
}

struct Merge<'a, E> {
    streams: Vec<Stream<E>>,
    heap: Vec<usize>,
    compare: &'a Compare<'a>,
    unavailable: fn() -> E,
    layout: &'a RowLayout,
    control: ExecContext<'a>,
}

/// Live workers and suspended cursors order equal keys by stream id.
pub(super) fn sift(
    heap: &mut [usize],
    mut root: usize,
    compare: impl Fn(usize, usize) -> Result<Ordering, Error>,
) -> Result<(), Error> {
    let precedes = |a: usize, b: usize| Ok::<_, Error>(compare(a, b)?.then(a.cmp(&b)).is_lt());
    while root < heap.len() / 2 {
        let mut child = root * 2 + 1;
        if child + 1 < heap.len() && precedes(heap[child + 1], heap[child])? {
            child += 1;
        }
        if !precedes(heap[child], heap[root])? {
            break;
        }
        heap.swap(root, child);
        root = child;
    }
    Ok(())
}

impl<E: From<Error> + From<MemoryLimit> + From<ReadInterruption>> Merge<'_, E> {
    fn sift(&mut self, root: usize) -> Result<(), Error> {
        sift(&mut self.heap, root, |left, right| {
            (self.compare)(
                self.streams[left].input.head(self.layout)?,
                self.streams[right].input.head(self.layout)?,
            )
        })
    }

    fn start(&mut self, max: NonZeroUsize) -> Result<(), E> {
        // Open all ordered ranges before waiting for the first head.
        for stream in &self.streams {
            stream.request(max);
        }
        for (slot, stream) in self.streams.iter_mut().enumerate() {
            if stream.receive(self.control, self.unavailable)? {
                stream.input.loaded::<E>(max)?;
                self.heap.push(slot);
            }
        }
        for root in (0..self.heap.len() / 2).rev() {
            self.sift(root)?;
        }
        Ok(())
    }

    // Do not poll the winning stream until the next output is requested.
    fn advance(&mut self, max: NonZeroUsize) -> Result<(), E> {
        if let Some(&winner) = self.heap.first() {
            let stream = &mut self.streams[winner];
            if stream.input.batch.logical_len() == 0 {
                stream.request(max);
                if !stream.receive(self.control, self.unavailable)? {
                    self.heap.swap_remove(0);
                    return self.sift(0).map_err(E::from);
                }
                stream.input.loaded::<E>(max)?;
            }
            self.sift(0)?;
        }
        Ok(())
    }
}

/// Send one bounded round before waiting, including when the leader
/// owns a range. A round survives short output and smaller later requests.
pub(super) fn unordered<E: From<Error> + From<MemoryLimit> + From<ReadInterruption>>(
    mut streams: Vec<Stream<E>>,
    mut local: Option<&mut super::query::ColumnPull<'_, E>>,
    layout: &RowLayout,
    unavailable: fn() -> E,
    memory: &MemoryBudget,
    control: ExecContext<'_>,
    run: &mut ColumnRun<'_, E>,
) -> Result<(), E> {
    let mut charge = memory.reserve();
    charge.grow(streams.capacity() * size_of::<Stream<E>>())?;
    let mut pending = 0;
    let mut next = 0;
    run(&mut |max, output| {
        output.clear();
        loop {
            control.check()?;
            if pending == 0 {
                let local_count = usize::from(local.is_some());
                let total = max.get().min(streams.len() + local_count);
                if total == 0 {
                    return Ok(PullResult::End);
                }
                let demand = |index| {
                    let rows = max.get() / total + usize::from(index < max.get() % total);
                    NonZeroUsize::new(rows).unwrap()
                };
                next = 0;
                pending = total - local_count;
                for (index, stream) in streams[..pending].iter().enumerate() {
                    stream.request(demand(index + local_count));
                }
                if let Some(pull) = local.as_mut() {
                    if pull(demand(0), output)? == PullResult::Data {
                        return Ok(PullResult::Data);
                    }
                    local = None;
                    continue;
                }
            }
            let stream = &mut streams[next];
            if stream.input.batch.logical_len() == 0 && !stream.receive(control, unavailable)? {
                streams.remove(next);
                pending -= 1;
                continue;
            }
            let input = &mut stream.input;
            let end = input
                .batch
                .physical_len()
                .min(input.offset.saturating_add(max.get()));
            if input.offset == 0 && end == input.batch.physical_len() {
                std::mem::swap(output, &mut input.batch);
            } else {
                output
                    .replace(
                        layout,
                        input.batch.physical_len(),
                        input.batch.columns().iter().cloned(),
                        RowSet::Range(input.offset..end),
                    )
                    .map_err(Error::from)?;
                input.offset = end;
                if end < input.batch.physical_len() {
                    return Ok(PullResult::Data);
                }
                input.batch.clear();
            }
            next += 1;
            pending -= 1;
            return Ok(PullResult::Data);
        }
    })
}

pub(super) fn combine<E: From<Error> + From<MemoryLimit> + From<ReadInterruption>>(
    streams: Vec<Stream<E>>,
    layout: &RowLayout,
    compare: Option<&Compare<'_>>,
    unavailable: fn() -> E,
    memory: &MemoryBudget,
    cache: &VectorCache,
    control: ExecContext<'_>,
    run: &mut ColumnRun<'_, E>,
) -> Result<(), E> {
    let Some(compare) = compare else {
        return unordered(streams, None, layout, unavailable, memory, control, run);
    };
    let mut charge = memory.reserve();
    charge.grow(streams.capacity() * size_of::<Stream<E>>())?;
    charge.grow(streams.len() * size_of::<usize>())?;
    let mut merge = Merge {
        heap: Vec::with_capacity(streams.len()),
        streams,
        compare,
        unavailable,
        layout,
        control,
    };
    let mut started = false;
    run(&mut |max, output| {
        output.clear();
        let mut columns = Columns::new(layout, cache, max.get());
        for offset in 0..max.get() {
            control.check()?;
            if started {
                merge.advance(NonZeroUsize::new(max.get() - offset).unwrap())?;
            } else {
                merge.start(max)?;
                started = true;
            }
            let Some(&winner) = merge.heap.first() else {
                break;
            };
            if !merge.streams[winner].input.emit::<E>(&mut columns)? {
                break;
            }
        }
        Ok(if columns.finish(output)? {
            PullResult::Data
        } else {
            PullResult::End
        })
    })
}
