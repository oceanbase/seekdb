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

use crate::operator::BatchSource;
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender};
use std::sync::Arc;

type Batch<R, E> = Result<Option<Vec<R>>, E>;

struct Worker<R, E> {
    request: SyncSender<NonZeroUsize>,
    reply: Receiver<Batch<R, E>>,
}

struct Gather<R, E> {
    workers: Vec<Worker<R, E>>,
    cancel: Arc<AtomicBool>,
    unavailable: fn() -> E,
}

impl<R, E> Drop for Gather<R, E> {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
    }
}

impl<R, E> BatchSource for Gather<R, E> {
    type Row = R;
    type Error = E;

    fn next_batch(&mut self, max_rows: NonZeroUsize) -> Batch<R, E> {
        while !self.workers.is_empty() {
            let count = max_rows.get().min(self.workers.len());
            for (index, worker) in self.workers[..count].iter().enumerate() {
                let demand = max_rows.get() / count + usize::from(index < max_rows.get() % count);
                worker
                    .request
                    .send(NonZeroUsize::new(demand).unwrap())
                    .map_err(|_| (self.unavailable)())?;
            }
            let mut rows = Vec::new();
            let mut active = Vec::with_capacity(self.workers.len());
            for (index, worker) in self.workers.drain(..).enumerate() {
                if index < count {
                    match worker
                        .reply
                        .recv()
                        .map_err(|_| (self.unavailable)())??
                    {
                        Some(batch) => rows.extend(batch),
                        None => continue,
                    }
                }
                active.push(worker);
            }
            self.workers = active;
            if !rows.is_empty() {
                return Ok(Some(rows));
            }
        }
        Ok(None)
    }
}

/// Open a cursor on its owning worker at first demand. Closing the gather
/// signals all workers and joins them before the borrowed statement can end.
pub fn with_partitions<P, S, E, T>(
    partitions: impl IntoIterator<Item = P>,
    io: impl crate::WorkerIo,
    open: impl Fn(P, Arc<AtomicBool>) -> Result<S, E> + Sync,
    unavailable: fn() -> E,
    run: impl FnOnce(&mut dyn BatchSource<Row = S::Row, Error = E>) -> Result<T, E>,
) -> Result<T, E>
where
    P: Send,
    S: BatchSource<Error = E>,
    S::Row: Send,
    E: Send,
{
    let cancel = Arc::new(AtomicBool::new(false));
    std::thread::scope(|scope| {
        let io = &io;
        let mut gather = Gather {
            workers: Vec::new(),
            cancel: cancel.clone(),
            unavailable,
        };
        for partition in partitions {
            let (request, requests) = sync_channel(1);
            let (replies, reply) = sync_channel(1);
            let open = &open;
            let cancelled = cancel.clone();
            std::thread::Builder::new()
                .name("sql-partition".into())
                .stack_size(4 * 1024 * 1024)
                .spawn_scoped(scope, move || {
                    let _io = io.enter();
                    let Ok(mut demand) = requests.recv() else {
                        return;
                    };
                    let mut source = match open(partition, cancelled.clone()) {
                        Ok(source) => source,
                        Err(err) => {
                            cancelled.store(true, Ordering::Release);
                            let _ = replies.send(Err(err));
                            return;
                        }
                    };
                    loop {
                        let batch = source.next_batch(demand);
                        if batch.is_err() {
                            cancelled.store(true, Ordering::Release);
                        }
                        let end = !matches!(batch, Ok(Some(_)));
                        if replies.send(batch).is_err() || end {
                            break;
                        }
                        match requests.recv() {
                            Ok(n) => demand = n,
                            Err(_) => break,
                        }
                    }
                })
                .map_err(|_| unavailable())?;
            gather.workers.push(Worker { request, reply });
        }
        run(&mut gather)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::operator::{ExecContext, Scan};
    use std::sync::atomic::AtomicUsize;
    use std::sync::Barrier;

    #[test]
    fn concurrent_gathers_share_slots_and_release_them_on_error() {
        let active = AtomicUsize::new(0);
        let control = ExecContext::default().with_worker_limit(3, &active);
        let held = control.reserve_workers(2);
        assert_eq!(held.count(), 2);
        let peer = ExecContext::default().with_worker_limit(3, &active);
        let result = std::thread::scope(|scope| {
            scope.spawn(|| {
                let remaining = peer.reserve_workers(4);
                assert_eq!(remaining.count(), 1);
                assert_eq!(control.reserve_workers(1).count(), 0);
                Err::<(), _>("aborted query")
            }).join().unwrap()
        });
        assert!(result.is_err());
        assert_eq!(control.reserve_workers(4).count(), 1);
        assert_eq!(control.with_worker_limit(1, &active).reserve_workers(1).count(), 0);
        drop(held);
        assert_eq!(control.without_workers().reserve_workers(1).count(), 0);
        assert_eq!(control.reserve_workers(4).count(), 3);
    }

    #[test]
    fn bounded_pulls_then_drop_close_every_open_cursor() {
        let pulls = AtomicUsize::new(0);
        let released = AtomicUsize::new(0);
        struct Cursor<'a>(&'a AtomicUsize);
        impl Drop for Cursor<'_> {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::Release);
            }
        }
        with_partitions(
            [0, 1],
            (),
            |partition, _| {
                let resource = Cursor(&released);
                let pulls = &pulls;
                let mut position = 0;
                Ok(Scan(move || {
                    let _hold = &resource;
                    pulls.fetch_add(1, Ordering::Relaxed);
                    position += 1;
                    Ok(Some((partition, position)))
                }))
            },
            || (),
            |source| {
                let three = NonZeroUsize::new(3).unwrap();
                assert_eq!(
                    source.next_batch(three)?,
                    Some(vec![(0, 1), (0, 2), (1, 1)])
                );
                assert_eq!(source.next_batch(NonZeroUsize::MIN)?, Some(vec![(0, 3)]));
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(pulls.load(Ordering::Acquire), 4);
        assert_eq!(released.load(Ordering::Acquire), 2);
    }

    #[test]
    fn gather_error_cancels_and_joins_inflight_partition() {
        let barrier = Barrier::new(2);
        let finished = AtomicBool::new(false);
        let result = with_partitions(
            [false, true],
            (),
            |fails, cancel| {
                let (barrier, finished) = (&barrier, &finished);
                Ok(Scan(move || -> Result<Option<()>, i32> {
                    barrier.wait();
                    if fails {
                        Err(42)
                    } else {
                        let start = std::time::Instant::now();
                        while !cancel.load(Ordering::Acquire) {
                            assert!(
                                start.elapsed().as_secs() < 5,
                                "worker did not observe cancellation"
                            );
                            std::thread::yield_now();
                        }
                        finished.store(true, Ordering::Release);
                        Ok(None)
                    }
                }))
            },
            || 99,
            |source| source.next_batch(NonZeroUsize::new(2).unwrap()),
        );
        assert_eq!(result, Err(42));
        assert!(finished.load(Ordering::Acquire));
    }
}
