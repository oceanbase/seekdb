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

//! Run partition branches on worker-local readers of the statement snapshot.
//! Bounded channels let the leader stop before draining all worker results.
use super::*;
use physical_plan::{BoundSortKey, SortKey};
use std::sync::mpsc::{sync_channel, Receiver};
type Batch = Vec<Vec<ScalarValue>>;
type Stream<E> = Receiver<Result<Option<Batch>, E>>;

pub(super) fn gather<R: StatementReader>(
    owner: &Operator<R::Table, R::Index>,
    input: &Operator<R::Table, R::Index>,
    workers: usize,
    owners: &[Option<usize>],
    keys: &[SortKey],
    parameters: &[ScalarValue],
    reader: &R,
    control: ExecContext<'_>,
    memory: &MemoryBudget,
    run: &mut Run<'_, R::Error>,
) -> Result<(), R::Error> {
    let bound = match input {
        Operator::Sort { input_layout, .. } => SortKey::bind_all(keys, input_layout)?,
        _ if keys.is_empty() => vec![],
        _ => return Err(Error::InvalidProgram.into()),
    };
    let stop = AtomicBool::new(false);
    let interrupted = |now| stop.load(Ordering::Acquire) || control.execution().probe_cancelled(now);
    let worker_control = control.participant(workers + 1).without_workers().with_cancellation_probe(&interrupted);
    let io = R::worker_io();
    std::thread::scope(|scope| {
        let io = &io;
        let _stop = StopWorkers(&stop);
        let mut streams = Vec::with_capacity(workers);
        for id in 0..workers {
            let open = reader.worker_reader().ok_or_else(R::worker_unavailable)?;
            let (tx, rx) = sync_channel(1);
            std::thread::Builder::new()
                .name("sql-partition".into())
                .stack_size(4 << 20)
                .spawn_scoped(scope, move || {
                    let _io = io.enter();
                    let control = worker_control;
                    let reader = open();
                    let memory = MemoryBudget::from_context(control);
                    let result = physical_expr::with_standalone_context(|eval| {
                        let execution = control.execution();
                        let eval = eval.with_control(&execution);
                        let slots = crate::operator::projection::scan_slots(input);
                        let inputs = Inputs {
                            parameters,
                            worker: Some(PartitionWorker { id, count: workers, owners }),
                            scan_slots: slots.as_deref(),
                            constants: &apply::Constants::default(),
                        };
                        instantiate(
                            input,
                            inputs,
                            &reader,
                            control,
                            eval,
                            &memory,
                            &mut |pull| {
                                while let Some(rows) = pull(NonZeroUsize::new(64).unwrap())? {
                                    if tx.send(Ok(Some(rows))).is_err() {
                                        break;
                                    }
                                }
                                Ok(())
                            },
                        )
                    });
                    let _ = tx.send(result.map(|()| None));
                })
                .map_err(|_| R::worker_unavailable())?;
            streams.push(rx);
        }
        if let Some(metrics) = control.metrics {
            metrics.record_workers(owner, streams.len());
        }
        combine::<R>(&streams, &bound, control, memory, run)
    })
}

// Reuse the executor's typed merge, including collation, NULL placement
// and descending keys. An unordered Gather only needs concatenation.
fn combine<R: StatementReader>(
    streams: &[Stream<R::Error>],
    keys: &[BoundSortKey<'_>],
    control: ExecContext<'_>,
    memory: &MemoryBudget,
    run: &mut Run<'_, R::Error>,
) -> Result<(), R::Error> {
    // A linear chain of pull closures grows the stack once per worker.
    // Merge adjacent halves to preserve stream order and bound the depth.
    if streams.len() > 1 {
        let (left, right) = streams.split_at(streams.len() / 2);
        return combine::<R>(left, keys, control, memory, &mut |head| {
            combine::<R>(right, keys, control, memory, &mut |tail| {
                if keys.is_empty() {
                    run(&mut |n| match head(n)? {
                        Some(batch) => Ok(Some(batch)),
                        None => tail(n),
                    })
                } else {
                    crate::operator::sort::merge(head, tail, keys, memory, &|| Ok(control.check()?), run)
                }
            })
        });
    }
    let first = streams.first().ok_or(Error::InvalidProgram)?;
    let mut rows = Vec::new().into_iter();
    let mut done = false;
    let mut pull = |n: NonZeroUsize| {
        control.check()?;
        if done {
            return Ok(None);
        }
        if rows.len() == 0 {
            let Some(batch) = first.recv().map_err(|_| R::worker_unavailable())?? else {
                done = true;
                return Ok(None);
            };
            rows = batch.into_iter();
        }
        Ok(Some(rows.by_ref().take(n.get()).collect()))
    };
    run(&mut pull)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fewer_participants_cover_whole_branches_and_shared_ranges_once() {
        let owners = [Some(0), Some(1), Some(2), Some(3), Some(4), None];
        let shared = PrimaryScan::ParallelRanges(Box::new([
            i64::MIN..=-2, -1..=0, 1..=4, 5..=8, 9..=i64::MAX,
        ]));
        for count in 1..=5 {
            let mut visits = [0; 5];
            let mut next = Some(i64::MIN);
            for id in 0..count {
                let worker = Some(PartitionWorker { id, count, owners: &owners });
                let inputs = Inputs { worker, parameters: &[], scan_slots: None, constants: &apply::Constants::default() };
                for (index, visits) in visits.iter_mut().enumerate() {
                    if inputs.append_child(index).unwrap().is_some() {
                        *visits += 1;
                    }
                }
                let child = inputs.append_child(5).unwrap().unwrap();
                let mut values = Vec::new();
                let Some(ScanBounds::PrimaryRange { first, last }) = child.primary_bounds(&shared, &mut values).unwrap() else {
                    panic!("missing shared range");
                };
                assert_eq!(Some(first), next);
                assert!(first <= last);
                next = last.checked_add(1);
            }
            assert_eq!(visits, [1; 5]);
            assert_eq!(next, None);
        }
    }
}
