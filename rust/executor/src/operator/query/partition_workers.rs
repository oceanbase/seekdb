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
use physical_plan::SortKey;
use std::sync::mpsc::sync_channel;

/// False requests a leader retry. In that case the caller has not seen any rows.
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
) -> Result<bool, R::Error> {
    if workers == 0 {
        return Err(Error::InvalidProgram.into());
    }
    let private_count = matches!(input, Operator::Aggregate { input, keys, sets, .. }
        if keys.is_empty() && sets.is_empty() && matches!(input.unary_input(),
            Some(Operator::Join { method: physical_plan::JoinMethod::CountedHash { .. }, .. })));
    let retry = AtomicBool::new(false);
    let mut partials = Vec::new();
    let bound = match input {
        Operator::Sort { input_layout, .. } => SortKey::bind_all(keys, input_layout)?,
        _ if keys.is_empty() => vec![],
        _ => return Err(Error::InvalidProgram.into()),
    };
    let stop = AtomicBool::new(false);
    let interrupted = |now| stop.load(Ordering::Acquire) || control.execution().probe_cancelled(now);
    let worker_control = control.participant(workers + 1).without_workers().with_cancellation_probe(&interrupted);
    let io = R::worker_io();
    let result = std::thread::scope(|scope| {
        let io = &io;
        let retry = &retry;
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
                    let (budget, exhausted) = if private_count {
                        let (budget, exhausted) = memory.private_count_worker(workers + 1, worker_control);
                        (Some(budget), Some(exhausted))
                    } else {
                        (None, None)
                    };
                    let result = run_worker(
                        input,
                        parameters,
                        Some(PartitionWorker { id, count: workers, owners }),
                        open(),
                        worker_control,
                        budget,
                        &mut |pull| crate::operator::streams::publish(pull, &tx),
                    );
                    if result.is_err() && exhausted.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
                        retry.store(true, Ordering::Relaxed);
                    }
                    let _ = tx.send(result.map(|()| None));
                })
                .map_err(|_| R::worker_unavailable())?;
            streams.push(rx);
        }
        if let Some(metrics) = control.metrics {
            metrics.record_workers(owner, streams.len());
        }
        let compare = |a: &[ScalarValue], b: &[ScalarValue]| {
            crate::operator::sort::compare_rows(a, b, &bound)
        };
        // A private count emits one partial per worker. Keep them here
        // until all builds succeed so a serial retry cannot double-count.
        let mut collect = |pull: &mut Pull<'_, R::Error>| {
            while let Some(batch) = pull(NonZeroUsize::MIN)? {
                partials.extend(batch);
            }
            Ok(())
        };
        crate::operator::streams::combine(
            streams,
            if bound.is_empty() {
                None
            } else {
                Some(&compare)
            },
            R::worker_unavailable,
            memory,
            control,
            if private_count { &mut collect } else { run },
        )
    });
    if result.is_err() && retry.load(Ordering::Relaxed) { return Ok(false); }
    result?;
    if private_count {
        let mut rows = partials.into_iter();
        send_rows(Scan(|| Ok(rows.next())), run)?;
    }
    Ok(true)
}
