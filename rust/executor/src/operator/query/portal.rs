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
    CollectOrdered,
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
        } else if crate::operator::projection::ordered_stream(&plan.root) {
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

    /// SQL cursors save typed values for later FETCH and MOVE. A later
    /// consumer resolves display names, so only operator effects constrain
    /// pulls here. A live protocol portal uses start instead.
    pub fn start_retained(
        plan: PhysicalPlan<T, I>,
        parameters: Vec<ScalarValue>,
        memory: &MemoryBudget,
    ) -> Self {
        let ordered = crate::operator::projection::needs_row_order(&plan.root);
        Self::open(
            plan,
            parameters,
            memory,
            if ordered {
                Delivery::CollectOrdered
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

    /// A suspended execution borrows services only during this call. The
    /// caller can keep the returned compact batch across cursor movements.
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
            if let Some(row) = self.pending.take() {
                *output = *row;
                return Ok(true);
            }
            if matches!(self.delivery, Delivery::CollectOrdered) && max.get() > 1 {
                // Ordered evaluation need not create one retained directory
                // entry per row. Stop at the current motion or byte bound.
                let mut chunk = DataChunk::default();
                let mut pull = |chunk: &mut DataChunk| {
                    root.next(
                        &self.plan.root,
                        &ctx,
                        &mut None,
                        &mut None,
                        NonZeroUsize::MIN,
                        chunk,
                    )
                };
                if pull(&mut chunk)? == PullResult::End {
                    return Ok(false);
                }
                // A retained row can already be a complete byte-limited
                // batch. Forward it without creating another payload.
                let target = columnar::SCAN_BYTES
                    .min(column_batch::MemoryAccount::capacity_limit(&self.memory) / 4)
                    .max(1);
                let bytes = chunk.buffer_bytes();
                let capacity = max
                    .get()
                    .min(column_batch::MAX_ROWS)
                    .min((target / bytes.max(1)).max(1));
                if capacity == 1 {
                    *output = if matches!(chunk.rows(), column_batch::RowSet::All) {
                        chunk
                    } else {
                        chunk
                            .compact(&self.plan.output, &self.cache)
                            .map_err(Error::from)?
                    };
                    control.check()?;
                    return Ok(true);
                }
                let mut columns =
                    column_batch::RowCollector::new(&self.plan.output, &self.cache, capacity);
                for offset in 0..capacity {
                    if offset != 0 && pull(&mut chunk)? == PullResult::End {
                        break;
                    }
                    if offset != 0 && columns.append_bytes(&chunk) >= target {
                        let row = if matches!(chunk.rows(), column_batch::RowSet::All) {
                            chunk
                        } else {
                            chunk
                                .compact(&self.plan.output, &self.cache)
                                .map_err(Error::from)?
                        };
                        self.pending = Some(Box::new(row));
                        break;
                    }
                    let (next, bytes) = columns.append(&chunk).map_err(Error::from)?;
                    chunk.clear();
                    columns = next;
                    if bytes >= target {
                        break;
                    }
                }
                control.check()?;
                columns.finish(output).map_err(Error::from)?;
                return Ok(true);
            }
            let pulled = root.next(&self.plan.root, &ctx, &mut None, &mut None, max, output)?;
            control.check()?;
            if pulled == PullResult::End {
                return Ok(false);
            }
            if !matches!(output.rows(), column_batch::RowSet::All) {
                *output = output
                    .compact(&self.plan.output, &self.cache)
                    .map_err(Error::from)?;
            }
            Ok(true)
        })();
        if !matches!(result, Ok(true)) {
            output.clear();
            self.close();
        }
        result
    }

    pub fn read_into<R: StatementReader<Table = T, Index = I, Error = E>>(
        &mut self,
        reader: &R,
        control: ExecContext<'_>,
        eval: EvalContext<'_>,
        output: &mut RowBatch,
    ) -> Result<(), E> {
        output.clear();
        let mut chunk = DataChunk::default();
        if self.next(reader, control, eval, output.required_rows(), &mut chunk)? {
            let rows = (0..chunk.logical_len())
                .map(|index| {
                    let mut row = Vec::new();
                    chunk
                        .row(&self.plan.output, index, &mut row)
                        .map_err(Error::from)?;
                    Ok(row)
                })
                .collect::<Result<Vec<_>, Error>>();
            match rows {
                Ok(rows) => output.append(rows),
                Err(error) => {
                    self.close();
                    return Err(error.into());
                }
            }
        }
        Ok(())
    }

    /// One cursor motion can make many pulls. Drop idle capacity only when
    /// control actually returns to the caller of FETCH or MOVE.
    pub fn suspend(&self) {
        self.cache.clear_idle();
    }
}
