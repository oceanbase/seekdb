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

//! A single-copy gather runs the complete child on one worker. The
//! leader pulls batches on demand so early exit does not drain the child.
use super::*;
use crate::operator::streams;

pub(super) fn gather<R: StatementReader>(
    owner: &Operator<R::Table, R::Index>,
    input: &Operator<R::Table, R::Index>,
    parameters: &[ScalarValue],
    reader: &R,
    control: ExecContext<'_>,
    memory: &MemoryBudget,
    run: &mut ColumnRun<'_, R::Error>,
) -> Result<(), R::Error> {
    let open = reader.worker_reader().ok_or_else(R::worker_unavailable)?;
    let stop = AtomicBool::new(false);
    let interrupted =
        |now| stop.load(Ordering::Acquire) || control.execution().probe_cancelled(now);
    let worker_control = control.with_cancellation_probe(&interrupted);
    std::thread::scope(|scope| {
        let _stop = StopWorkers(&stop);
        let (worker, stream) = streams::channel(memory, &Default::default());
        let cache = column_cache(memory);
        let output = cache.clone();
        std::thread::Builder::new()
            .name("sql-gather".into())
            .stack_size(4 << 20)
            .spawn_scoped(scope, move || {
                let metrics = worker_control.worker_metrics(0);
                let worker_control = metrics.as_ref().map_or(worker_control, |m| worker_control.with_metrics(m));
                worker.serve(|run| {
                    run_worker(
                        input,
                        parameters,
                        Worker::SingleCopy,
                        None,
                        open(),
                        worker_control,
                        &output,
                        run,
                    )
                });
            })
            .map_err(|_| R::worker_unavailable())?;
        if let Some(metrics) = control.metrics {
            metrics.record_workers(owner, 1);
        }
        streams::combine(
            vec![stream],
            &input.output,
            None,
            R::worker_unavailable,
            memory,
            &cache,
            control,
            run,
        )
    })
}
