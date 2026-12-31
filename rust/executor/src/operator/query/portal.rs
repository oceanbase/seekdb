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

use super::*;

enum Delivery {
    Batch,
    Row,
    Stream,
    CollectOrdered { labels: bool },
}

/// An execution that outlives its opening statement. The plan and its state
/// tree are paired once, so later calls cannot accidentally use another plan.
pub struct QueryExecution<T, I, E> {
    plan: PhysicalPlan<T, I>,
    parameters: Vec<ScalarValue>,
    root: Option<Box<OperatorState<E>>>,
    slots: Option<Vec<usize>>,
    delivery: Delivery,
    emitting: bool,
    // One row already requested by a retained FETCH, too wide to copy
    // into its prefix. It owns its buffers until delivery or close.
    pending: Option<Box<DataChunk>>,
    constants: apply::Constants,
    memory: MemoryBudget,
    cache: VectorCache,
}

impl<
    T,
    I,
    E: Send + From<Error> + From<ReadInterruption> + From<crate::operator::MemoryLimit> + 'static,
> QueryExecution<T, I, E>
{
    pub fn start(
        plan: PhysicalPlan<T, I>,
        parameters: Vec<ScalarValue>,
        memory: &MemoryBudget,
    ) -> Self {
        let delivery = if super::batch::Order::bind(&plan.root).operators {
            Delivery::Row
        } else if crate::operator::order::ordered_stream(&plan.root) {
            Delivery::Stream
        } else {
            Delivery::Batch
        };
        Self::open(plan, parameters, memory, delivery, true)
    }

    /// FETCH can publish a prefix before a later error. MOVE and internal
    /// positioning have no receiver, including when an Append switches arms.
    pub fn begin_motion(&mut self, emitting: bool) {
        self.emitting = emitting;
    }

    /// A SQL cursor can switch from MOVE to live FETCH. Symbolic names
    /// must reach the encoder before the next row changes their visibility.
    /// Other ordered expressions can still collect a complete FETCH batch.
    pub fn start_retained(
        plan: PhysicalPlan<T, I>,
        parameters: Vec<ScalarValue>,
        memory: &MemoryBudget,
    ) -> Self {
        let order = super::batch::Order::bind(&plan.root);
        Self::open(
            plan,
            parameters,
            memory,
            if order.operators {
                Delivery::CollectOrdered {
                    labels: order.labels,
                }
            } else {
                Delivery::Batch
            },
            false,
        )
    }

    fn open(
        plan: PhysicalPlan<T, I>,
        parameters: Vec<ScalarValue>,
        memory: &MemoryBudget,
        delivery: Delivery,
        emitting: bool,
    ) -> Self {
        Self {
            root: Some(OperatorState::start(&plan.root, memory)),
            slots: crate::operator::projection::scan_slots(&plan.root),
            delivery,
            emitting,
            pending: None,
            constants: apply::Constants::default(),
            memory: memory.clone(),
            cache: column_cache(memory),
            plan,
            parameters,
        }
    }

    /// Discard all cursors and statement-local subquery values together.
    pub fn close(&mut self) {
        self.root = None;
        self.pending = None;
        self.cache.close();
        self.constants = apply::Constants::default();
    }

    pub fn layout(&self) -> &sql_types::RowLayout {
        &self.plan.output
    }

    /// Copy a sparse result only if the caller will keep it past delivery.
    /// Streaming FETCH and retained cursors both accept selected positions.
    pub fn prepare_retention(
        &self,
        control: ExecContext<'_>,
        batch: &mut DataChunk,
    ) -> Result<(), E> {
        if super::sparse_for_retention(batch) {
            let (dense, copied) = batch
                .copy_to(&self.plan.output, &self.cache)
                .map_err(Error::from)?;
            if let Some(metrics) = control.metrics {
                metrics.record_copy(&self.plan.root, copied);
            }
            *batch = dense;
        }
        Ok(())
    }

    /// A suspended execution borrows services only during this call.
    pub fn next<R: StatementReader<Table = T, Index = I, Error = E>>(
        &mut self,
        reader: &R,
        control: ExecContext<'_>,
        eval: EvalContext<'_>,
        demand: NonZeroUsize,
        output: &mut DataChunk,
    ) -> Result<bool, E> {
        output.clear();
        let Some(root) = &mut self.root else {
            return Ok(false);
        };
        let execution = control.execution();
        let ctx = Context {
            reader,
            control,
            eval: eval.with_control(&execution),
            inputs: Inputs {
                cache: &self.cache,
                emitting: self.emitting,
                worker: None,
                range: None,
                counts: None,
                parameters: &self.parameters,
                scan_slots: self.slots.as_deref(),
                constants: &self.constants,
            },
            memory: &self.memory,
        };
        // FETCH bounds every child request. An ordered chain must deliver
        // each result before performing effects for the following position.
        let max = if matches!(self.delivery, Delivery::Row)
            || self.emitting && matches!(self.delivery, Delivery::Stream)
        {
            NonZeroUsize::MIN
        } else {
            demand
        };
        let result = (|| {
            control.check()?;
            if matches!(self.delivery, Delivery::CollectOrdered { .. })
                && (max.get() > 1 || self.pending.is_some())
            {
                let produced = batch::collect_ordered(
                    &self.plan.output,
                    &self.cache,
                    column_batch::MemoryAccount::capacity_limit(&self.memory),
                    max,
                    self.emitting
                        && matches!(self.delivery, Delivery::CollectOrdered { labels: true }),
                    &mut self.pending,
                    output,
                    |chunk| {
                        root.next(
                            &self.plan.root,
                            &ctx,
                            &mut None,
                            &mut None,
                            NonZeroUsize::MIN,
                            chunk,
                        )
                    },
                )?;
                control.check()?;
                return Ok(produced);
            }
            let pulled = root.next(&self.plan.root, &ctx, &mut None, &mut None, max, output)?;
            control.check()?;
            if pulled == PullResult::End {
                return Ok(false);
            }
            Ok(true)
        })();
        if !matches!(result, Ok(true)) {
            output.clear();
            self.close();
        }
        result
    }

    /// One cursor motion can make many pulls. Drop idle capacity only when
    /// control actually returns to the caller of FETCH or MOVE.
    pub fn suspend(&self) {
        self.cache.clear_idle();
    }
}
