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
use physical_plan::InnerReuse;
use physical_plan::OperatorKind;
use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    sync::Arc,
};

type CachedRows = (Vec<Row>, Reservation);

#[derive(PartialEq, Eq, Hash)]
enum Key {
    Null,
    Integer(i64),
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
            Self::Text(bytes, ..) => bytes.len() + 2 * std::mem::size_of::<usize>(),
            _ => 0,
        }
    }
}

struct Cache {
    strategy: InnerReuse,
    entries: RefCell<HashMap<[Key; 2], Arc<CachedRows>>>,
    remaining: Cell<usize>,
    stats: Cell<crate::operator::CacheStats>,
}

impl Cache {
    fn new(strategy: InnerReuse, memory: &MemoryBudget) -> Self {
        Self {
            strategy,
            entries: RefCell::default(),
            remaining: Cell::new(
                memory
                    .sort_target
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

    fn rows(&self, outer: &[ScalarValue], memory: &MemoryBudget) -> Result<Rows, Error> {
        let read = |slot: physical_expr::InputSlot| {
            Key::read(outer.get(slot.0).ok_or(Error::MissingInput)?)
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
            rows: Vec::new(),
            reservation,
        })))
    }
}

// The pending entry belongs to the live probe, so stopping early or unwinding
// an error releases every retained row without publishing an incomplete key.
struct Pending {
    key: [Key; 2],
    rows: Vec<Row>,
    reservation: Reservation,
}

enum Rows {
    Stream,
    Filling(Box<Pending>),
    Shared(Arc<CachedRows>, usize),
}

impl Rows {
    fn next<E>(
        &mut self,
        cache: &Cache,
        read: impl FnOnce() -> Result<Option<Row>, E>,
    ) -> Result<Option<Row>, E> {
        match self {
            Self::Stream => return read(),
            Self::Shared(batch, index) => {
                let row = batch.0.get(*index).cloned();
                *index += usize::from(row.is_some());
                return Ok(row);
            }
            Self::Filling(_) => {}
        }
        let Self::Filling(mut entry) = std::mem::replace(self, Self::Stream) else {
            unreachable!()
        };
        let next = read()?;
        if let Some(row) = &next {
            if entry.reservation.reserve_slot(&mut entry.rows).is_err()
                || entry.reservation.grow(row_bytes(row)).is_err()
                || entry.reservation.bytes() > cache.remaining.get()
            {
                cache.record(|stats| stats.overflows += 1);
            } else {
                entry.rows.push(row.clone());
                *self = Self::Filling(entry);
            }
        } else {
            let Pending {
                key,
                rows,
                reservation,
            } = *entry;
            cache
                .remaining
                .set(cache.remaining.get() - reservation.bytes());
            cache
                .entries
                .borrow_mut()
                .insert(key, Arc::new((rows, reservation)));
        }
        Ok(next)
    }
}

struct Probe<E> {
    rows: Rows,
    inner: Option<Box<OperatorState<E>>>,
    prefixed: Option<(Row, Reservation)>,
}

/// Both scoped queries and suspended portals keep a single active inner
/// execution. Its outer tuple belongs to the nested loop until the probe ends.
pub(super) struct Lateral<E> {
    active: crate::operator::nested_loop::JoinState<Probe<E>>,
    cache: Cache,
    rescans: apply::Constants,
    tests: JoinState,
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
        Self {
            active: crate::operator::nested_loop::JoinState::new(memory),
            cache: Cache::new(condition.reuse, memory),
            rescans: apply::Constants::rescans(),
            tests: JoinState::new(condition, control),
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
            tests,
        } = self;
        let mut samples = control
            .metrics
            .map(|_| crate::operator::ProbeStats::default());
        let result = active.pull_with(
            child,
            child_layout,
            None,
            samples.as_mut(),
            |left, _| {
                let prefixed = if condition.parent_width == 0 {
                    None
                } else {
                    let parent = eval
                        .outer
                        .unwrap_or_default()
                        .get(..condition.parent_width)
                        .ok_or(Error::MissingInput)?;
                    let bindings = [parent, left].concat();
                    let mut held = memory.reserve();
                    held.grow(row_bytes(&bindings))?;
                    Some((bindings, held))
                };
                Ok(Probe {
                    rows: cache.rows(left, memory)?,
                    inner: None,
                    prefixed,
                })
            },
            |probe, left| {
                control.check()?;
                probe.rows.next(cache, || {
                    let inner = probe.inner.get_or_insert_with(|| {
                        if let Some(samples) = measurements {
                            samples.restart();
                        }
                        OperatorState::start(&plan.root, memory)
                    });
                    let outer = probe
                        .prefixed
                        .as_ref()
                        .map_or(left, |(row, _)| row.as_slice());
                    let context = Context {
                        inputs: inputs.rescanned(rescans).subquery(),
                        eval: EvalContext {
                            outer: Some(outer),
                            ..eval
                        },
                        reader,
                        control,
                        memory,
                    };
                    // Read exactly the row being probed. Stopping after a match
                    // must not run expressions for another inner row.
                    columnar::ChunkCursor::default().next(
                        &mut |request, output| {
                            inner.next(
                                &plan.root,
                                &context,
                                measurements,
                                &mut None,
                                request,
                                output,
                            )
                        },
                        &plan.output,
                        NonZeroUsize::MIN,
                    )
                })
            },
            condition.output,
            |row| qualify(row, condition, inputs, eval, reader, control, memory, tests),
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
