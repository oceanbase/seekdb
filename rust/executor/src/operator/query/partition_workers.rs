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
use crate::operator::{sort::SortEntry, streams};
use physical_plan::OperatorKind;
use physical_plan::SortKey;

pub(super) fn gather<R: StatementReader>(
    owner: &Operator<R::Table, R::Index>,
    input: &Operator<R::Table, R::Index>,
    workers: usize,
    owners: &[Option<usize>],
    slots: Option<&[usize]>,
    keys: &[SortKey],
    parameters: &[ScalarValue],
    reader: &R,
    control: ExecContext<'_>,
    memory: &MemoryBudget,
    run: &mut ColumnRun<'_, R::Error>,
) -> Result<bool, R::Error> {
    let participants = NonZeroUsize::new(workers).ok_or(Error::InvalidProgram)?;
    let private_count = matches!(&input.kind, OperatorKind::Aggregate { input, keys, sets, .. }
        if keys.is_empty() && sets.is_empty() && matches!(input.unary_input().map(|op| &op.kind),
            Some(OperatorKind::Join { method: physical_plan::JoinMethod::CountedHash { .. }, .. })));
    let retry = AtomicBool::new(false);
    let mut partials = Vec::new();
    let bound = match input {
        Operator {
            kind: OperatorKind::Sort { input_layout, .. },
            ..
        } => SortKey::bind_all(keys, input_layout)?,
        _ if keys.is_empty() => vec![],
        _ => return Err(Error::InvalidProgram.into()),
    };
    let stop = AtomicBool::new(false);
    let interrupted =
        |now| stop.load(Ordering::Acquire) || control.execution().probe_cancelled(now);
    let worker_control = control
        .participant(workers + 1).without_workers()
        .with_cancellation_probe(&interrupted);
    let result = std::thread::scope(|scope| {
        let retry = &retry;
        let _stop = StopWorkers(&stop);
        let mut streams = Vec::with_capacity(workers);
        let failure = Default::default();
        let cache = column_cache(memory);
        for id in 0..workers {
            let open = reader.worker_reader().ok_or_else(R::worker_unavailable)?;
            let (tx, rx) = streams::channel(memory, &failure);
            let output = cache.clone();
            std::thread::Builder::new()
                .name("sql-partition".into())
                .stack_size(4 << 20)
                .spawn_scoped(scope, move || {
                    let metrics = worker_control.worker_metrics(id);
                    let worker_control = metrics.as_ref().map_or(worker_control, |m| worker_control.with_metrics(m));
                    let (budget, exhausted) = private_count.then(|| memory.private_count_worker(workers + 1, worker_control)).unzip();
                    tx.serve(|run| {
                        let result = run_worker(
                            input,
                            parameters,
                            Worker::Partition { worker: PartitionWorker { id, count: workers, owners }, slots },
                            budget,
                            open(),
                            worker_control,
                            &output,
                            run,
                        );
                        if result.is_err() && exhausted.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
                            retry.store(true, Ordering::Relaxed);
                        }
                        result
                    });
                })
                .map_err(|_| R::worker_unavailable())?;
            streams.push(rx);
        }
        if let Some(metrics) = control.metrics {
            metrics.record_workers(owner, streams.len());
        }
        let compare = |a: SortEntry<'_>, b: SortEntry<'_>| a.compare(b, &bound);
        // Retain partial counts until all workers finish so a serial
        // retry cannot return the same count twice.
        // Request all partial counts together so workers can start in parallel.
        let mut collect = |pull: &mut ColumnPull<'_, R::Error>| {
            loop {
                let mut chunk = DataChunk::default();
                if pull(participants, &mut chunk)? == PullResult::End { return Ok(()); }
                partials.push(chunk);
            }
        };
        crate::operator::streams::combine(
            streams,
            &input.output,
            if bound.is_empty() {
                None
            } else {
                Some(&compare)
            },
            R::worker_unavailable,
            memory,
            &cache,
            control,
            if private_count { &mut collect } else { run },
        )
    });
    if result.is_err() && retry.load(Ordering::Relaxed) { return Ok(false); }
    result?;
    if private_count {
        let mut chunks = partials.into_iter();
        run(&mut |_, output| match chunks.next() {
            Some(chunk) => { *output = chunk; Ok(PullResult::Data) }
            None => { output.clear(); Ok(PullResult::End) }
        })?;
    }
    Ok(true)
}
