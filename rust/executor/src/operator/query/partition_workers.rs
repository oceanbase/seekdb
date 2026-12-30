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
use crate::operator::streams;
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
) -> Result<(), R::Error> {
    if workers == 0 {
        return Err(Error::InvalidProgram.into());
    }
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
        .participant(workers + 1)
        .with_cancellation_probe(&interrupted);
    std::thread::scope(|scope| {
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
                    tx.serve(|run| {
                        run_worker(
                            input,
                            parameters,
                            Worker::Partition { id, owners, slots },
                            open(),
                            worker_control,
                            &output,
                            run,
                        )
                    });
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
            run,
        )
    })
}
