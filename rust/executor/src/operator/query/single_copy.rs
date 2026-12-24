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
use std::sync::mpsc::sync_channel;

pub(super) fn gather<R: StatementReader>(
    owner: &Operator<R::Table, R::Index>,
    input: &Operator<R::Table, R::Index>,
    parameters: &[ScalarValue],
    reader: &R,
    control: ExecContext<'_>,
    run: &mut Run<'_, R::Error>,
) -> Result<(), R::Error> {
    let open = reader.worker_reader().ok_or_else(R::worker_unavailable)?;
    let stop = AtomicBool::new(false);
    let interrupted = |now| stop.load(Ordering::Acquire) || control.execution().probe_cancelled(now);
    let worker_control = control.with_cancellation_probe(&interrupted);
    std::thread::scope(|scope| {
        let _stop = StopWorkers(&stop);
        let (request, requests) = sync_channel::<NonZeroUsize>(1);
        let (reply, replies) = sync_channel(1);
        std::thread::Builder::new()
            .name("sql-gather".into())
            .stack_size(4 << 20)
            .spawn_scoped(scope, move || {
                let control = worker_control;
                let reader = open();
                let mut memory =
                    MemoryBudget::new(control.memory_budget_bytes(), control.spill_limit());
                memory.sort_target = control.sort_target;
                let result = crate::expression::with_standalone_context(|eval| {
                    let execution = control.execution();
                    let eval = eval.with_control(&execution);
                    let slots = crate::operator::projection::scan_slots(input);
                    let inputs = Inputs {
                        worker: None,
                        parameters,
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
                            while let Ok(n) = requests.recv() {
                                let rows = pull(n)?;
                                if rows.is_none() || reply.send(Ok(rows)).is_err() {
                                    break;
                                }
                            }
                            Ok(())
                        },
                    )
                });
                let _ = reply.send(result.map(|()| None));
            })
            .map_err(|_| R::worker_unavailable())?;
        if let Some(metrics) = control.metrics {
            metrics.record_workers(owner, 1);
        }
        let mut done = false;
        run(&mut |n| {
            if done {
                return Ok(None);
            }
            control.check()?;
            // A failed open can already have queued an error before the
            // first request. Read the response even if its receiver exited.
            let _ = request.send(n);
            let rows = replies.recv().map_err(|_| R::worker_unavailable())??;
            done = rows.is_none();
            Ok(rows)
        })
    })
}
