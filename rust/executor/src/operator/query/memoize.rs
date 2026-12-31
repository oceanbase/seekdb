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

//! A lateral scan may replay only a complete, successfully read result.
//! The cache and its memory charges are local to a nested-loop invocation.
use super::*;
use crate::operator::memory::Reservation;
use crate::operator::nested_loop::{Side, Visit};
use physical_plan::InnerReuse;
use physical_plan::OperatorKind;
use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    sync::Arc,
};

enum CachedResult {
    Batches(Vec<DataChunk>),
    Exists(bool),
}

type CachedRows = (CachedResult, Reservation);

#[derive(PartialEq, Eq, Hash)]
enum Key {
    Null,
    Integer(i64),
    // Lossless binary-mode key, including scale, NaN and infinities.
    Decimal(Box<str>),
    // Retain the stored representation too. Replaying a projected value
    // must preserve its physical size and compression metadata.
    Text(std::sync::Arc<[u8]>, Option<usize>, bool),
}

impl Key {
    fn read(value: &ScalarValue) -> Result<Self, Error> {
        if value.is_null() {
            Ok(Self::Null)
        } else if let Ok(Some(n)) = value.as_i64() {
            Ok(Self::Integer(n))
        } else if let Ok(Some(number)) = value.as_decimal() {
            Ok(Self::Decimal(number.to_sql_text().into_boxed_str()))
        } else {
            Ok(Self::Text(
                value.clone().into_bytes()?,
                value.stored_size(),
                value.is_pglz(),
            ))
        }
    }

    fn payload(&self) -> usize {
        match self {
            Self::Decimal(text) => text.len(),
            Self::Text(bytes, ..) => bytes.len() + 2 * std::mem::size_of::<usize>(),
            _ => 0,
        }
    }
}

struct Cache {
    strategy: InnerReuse,
    existence_only: bool,
    entries: RefCell<HashMap<[Key; 2], Arc<CachedRows>>>,
    remaining: Cell<usize>,
    stats: Cell<crate::operator::CacheStats>,
}

impl Cache {
    fn new(strategy: InnerReuse, memory: &MemoryBudget) -> Self {
        Self {
            strategy,
            existence_only: false,
            entries: RefCell::default(),
            remaining: Cell::new(
                memory
                    .hash_target
                    .or(memory.sort_target)
                    .unwrap_or(crate::operator::memory::DEFAULT_MEMORY_BUDGET_BYTES / 16),
            ),
            stats: Cell::default(),
        }
    }

    fn take_stats(&self) -> crate::operator::CacheStats {
        self.stats.take()
    }

    fn record(&self, update: impl FnOnce(&mut crate::operator::CacheStats)) {
        let mut stats = self.stats.get();
        update(&mut stats);
        self.stats.set(stats);
    }

    fn publish(&self, key: [Key; 2], result: CachedResult, reservation: Reservation, buffers: usize) {
        self.remaining.set(self.remaining.get() - reservation.bytes() - buffers);
        self.entries.borrow_mut().insert(key, Arc::new((result, reservation)));
    }

    fn rows(&self, outer: Side<'_>, memory: &MemoryBudget) -> Result<Rows, Error> {
        let read = |slot: physical_expr::InputSlot| {
            Key::read(&outer.value(slot.0)?)
        };
        let key = match self.strategy {
            InnerReuse::Memoize { slot, .. } => {
                // Lookup results depend on equality of the search values.
                // Only projected lateral parameters need the original storage metadata.
                let logical = match read(slot)? {
                    Key::Text(bytes, ..) => Key::Text(bytes, None, false),
                    key => key,
                };
                [logical, Key::Null]
            }
            InnerReuse::MemoizeBinary { first, second } => [
                read(first)?,
                second.map(read).transpose()?.unwrap_or(Key::Null),
            ],
            InnerReuse::MemoizePair { slots: [a, b] } => [read(a)?, read(b)?],
            _ => return Ok(Rows::Stream),
        };
        if let Some(batch) = self.entries.borrow().get(&key) {
            self.record(|stats| stats.hits += 1);
            return Ok(Rows::Shared(batch.clone(), 0));
        }
        self.record(|stats| stats.misses += 1);
        let overhead = size_of::<CachedRows>()
            + size_of_val(&key)
            + key[0].payload()
            + key[1].payload()
            + 3 * size_of::<usize>();
        let mut reservation = memory.reserve();
        if overhead > self.remaining.get() || reservation.grow(overhead).is_err() {
            self.record(|stats| stats.overflows += 1);
            return Ok(Rows::Stream);
        }
        Ok(Rows::Filling(Box::new(Pending {
            key,
            chunks: Vec::new(),
            buffers: 0,
            reservation,
        })))
    }
}

// The pending entry belongs to the live probe, so stopping early or unwinding
// an error releases every retained row without publishing an incomplete key.
struct Pending {
    key: [Key; 2],
    chunks: Vec<DataChunk>,
    buffers: usize,
    reservation: Reservation,
}

enum Rows {
    Stream,
    Filling(Box<Pending>),
    Shared(Arc<CachedRows>, usize),
}

impl Rows {
    fn visit<E: From<Error>, T, I>(
        &mut self,
        cache: &Cache,
        plan: &PhysicalPlan<T, I>,
        vectors: &VectorCache,
        control: ExecContext<'_>,
        read: impl FnOnce(&mut DataChunk) -> Result<PullResult, E>,
        visit: &mut Visit<'_, E>,
    ) -> Result<bool, E> {
        let deliver = |chunk: &DataChunk, visit: &mut Visit<'_, E>| {
            let position = chunk.rows().position(0, chunk.physical_len()).ok_or(Error::InvalidRow)?;
            visit(Side::Position(chunk, position, &plan.output))
        };
        if let Self::Shared(batch, index) = self {
            match &batch.0 {
                CachedResult::Batches(chunks) => {
                    let Some(chunk) = chunks.get(*index) else { return Ok(false) };
                    deliver(chunk, visit)?;
                }
                CachedResult::Exists(true) if *index == 0 => visit(Side::Values(&[]))?,
                CachedResult::Exists(_) => return Ok(false),
            }
            *index += 1;
            return Ok(true);
        }

        let mut chunk = DataChunk::default();
        let found = read(&mut chunk)? == PullResult::Data;
        if found {
            if chunk.logical_len() != 1 {
                return Err(Error::InvalidRow.into());
            }
            deliver(&chunk, visit)?;
        }
        let Self::Filling(mut entry) = std::mem::replace(self, Self::Stream) else {
            return Ok(found);
        };
        if cache.existence_only {
            cache.publish(entry.key, CachedResult::Exists(found), entry.reservation, 0);
        } else if !found {
            let Pending { key, chunks, reservation, buffers } = *entry;
            cache.publish(key, CachedResult::Batches(chunks), reservation, buffers);
        } else {
            if chunk.sparse_for_retention() {
                match chunk.copy_to(&plan.output, vectors) {
                    Ok((compact, bytes)) => {
                        if let Some(metrics) = control.metrics {
                            metrics.record_copy(&plan.root, bytes);
                        }
                        chunk = compact;
                    }
                    Err(column_batch::BatchError::MemoryLimit) => {
                        cache.record(|stats| stats.overflows += 1);
                        return Ok(true);
                    }
                    Err(error) => return Err(Error::from(error).into()),
                }
            }
            // The active Arrow buffers already charge the query. Include
            // them once in the cache limit, in addition to owned metadata.
            entry.buffers = entry.buffers.saturating_add(chunk.array_bytes());
            if entry.reservation.reserve_slot(&mut entry.chunks).is_err()
                || entry.reservation.grow(chunk.retained_metadata_bytes(entry.chunks.last())).is_err()
                || entry.reservation.bytes().saturating_add(entry.buffers) > cache.remaining.get()
            {
                cache.record(|stats| stats.overflows += 1);
            } else {
                entry.chunks.push(chunk);
                *self = Self::Filling(entry);
            }
        }
        Ok(found)
    }
}

struct Probe<E> {
    rows: Rows,
    inner: Option<Box<OperatorState<E>>>,
}

/// Both scoped queries and suspended portals keep a single active inner
/// execution. Its outer tuple belongs to the nested loop until the probe ends.
pub(super) struct Lateral<E> {
    active: crate::operator::nested_loop::JoinState<Probe<E>>,
    cache: Cache,
    rescans: apply::Constants,
    pub(super) tests: JoinState,
    pub(super) replay: Option<state::Replay<E>>,
    pub(super) first: Option<DataChunk>,
}

impl<
        E: Send + From<Error> + From<ReadInterruption> + From<crate::operator::MemoryLimit> + 'static,
    > Lateral<E>
{
    pub(super) fn new<T, I>(
        condition: &physical_plan::JoinCondition<T, I>,
        control: ExecContext<'_>,
        memory: &MemoryBudget,
    ) -> Self {
        // A residual ON predicate can reject an early row, or depend on
        // an outer field that is not in the inner plan's cache key.
        let mut cache = Cache::new(condition.reuse, memory);
        cache.existence_only = condition.output == physical_plan::JoinOutput::Anti
            && condition.reuse != InnerReuse::ScalarHash
            && condition.predicates.is_empty() && condition.on_probes.is_empty();
        Self {
            active: crate::operator::nested_loop::JoinState::new(memory),
            cache,
            rescans: apply::Constants::rescans(),
            tests: JoinState::new(condition, control),
            replay: (condition.reuse == InnerReuse::Rescan && !condition.lateral)
                .then(|| state::Replay::new(condition, memory)).flatten(),
            first: None,
        }
    }

    pub(super) fn pull<'a, R: StatementReader<Error = E>>(
        &mut self,
        node: &'a Operator<R::Table, R::Index>,
        ctx: &Context<'_, R>,
        child: &mut ColumnPull<'_, E>,
        child_layout: &RowLayout,
        measurements: &mut Option<state::Measurements<'a, R::Table, R::Index>>,
        columns: &mut columnar::Columns<'_>,
    ) -> Result<(), E> {
        let Operator {
            kind:
                OperatorKind::Join {
                    inner: physical_plan::Inner::Query(plan),
                    method,
                    condition,
                    ..
                },
            ..
        } = node
        else {
            return Err(R::invalid_row());
        };
        let Context {
            reader,
            inputs,
            control,
            eval,
            memory,
        } = *ctx;
        let Self {
            active,
            cache,
            rescans,
            tests, first, ..
        } = self;
        let mut samples = control
            .metrics
            .map(|_| crate::operator::ProbeStats::default());
        let result = active.pull_with(
            &mut |max, batch| match first.take() {
                Some(binding) => { *batch = binding; Ok(PullResult::Data) }
                None => child(max, batch),
            },
            child_layout,
            NonZeroUsize::MIN,
            None,
            samples.as_mut(),
            |left, _| {
                if condition.lateral && condition.parent_width > eval.outer.unwrap_or_default().len() {
                    return Err(Error::MissingInput.into());
                }
                Ok(Probe {
                    rows: cache.rows(left, memory)?,
                    inner: None,
                })
            },
            |probe, left, visit| {
                control.check()?;
                probe.rows.visit(cache, plan, inputs.cache, control, |output| {
                    let inner = probe.inner.get_or_insert_with(|| {
                        if let Some(samples) = measurements {
                            samples.restart();
                        }
                        OperatorState::start(&plan.root, memory)
                    });
                    let read = |slot: usize| {
                        if slot < condition.parent_width {
                            eval.outer.ok_or(Error::MissingInput)?.value(slot)
                        } else {
                            left.value(slot - condition.parent_width)
                        }
                    };
                    let outer = if condition.lateral {
                        Some(physical_expr::OuterBindings::new(condition.parent_width + left.len(), &read))
                    } else {
                        eval.outer
                    };
                    let context = Context {
                        inputs: inputs.rescanned(rescans).subquery(),
                        eval: EvalContext { outer, ..eval },
                        reader,
                        control,
                        memory,
                    };
                    // Independent rescans use Replay. This dependent probe
                    // can stop after one match or observe the next call.
                    inner.next(&plan.root, &context, measurements, &mut None, NonZeroUsize::MIN, output)
                }, visit)
            },
            condition.output,
            |row| {
                if condition.reuse == physical_plan::InnerReuse::ScalarHash {
                    let physical_plan::JoinMethod::HashPairs { keys, .. } = method else {
                        return Err(R::invalid_row());
                    };
                    return Ok(crate::operator::full_hash::equal_keys(row, keys)?);
                }
                qualify(row, condition, inputs, eval, reader, control, memory, tests)
            },
            // The parent may report a diagnostic or stop after this match.
            NonZeroUsize::MIN,
            columns,
        );
        tests.record_pull(control, node, samples);
        if let Some(metrics) = control.metrics {
            let events = cache.take_stats();
            if events.hits != 0 || events.misses != 0 || events.overflows != 0 {
                metrics.record_cache(node, events);
            }
        }
        result
    }
}
