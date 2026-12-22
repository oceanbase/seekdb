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

//! Rescan a table directly or reuse an uncorrelated inner query's result.
//! Both the child and the retained rows charge the same statement budget.

use super::*;
use crate::memory::Reservation;
use crate::plan::Inner;

type Entry = (i64, usize, Vec<ScalarValue>);

pub(super) fn exists<R: StatementReader>(
    cache: &std::cell::OnceCell<Option<IntegerKeys>>,
    reader: &R,
    table: &R::Table,
    key: Option<&ScalarValue>,
    slot: scalar::InputSlot,
    control: ExecContext<'_>,
    memory: &MemoryBudget,
) -> Result<ScalarValue, R::Error> {
    let key = match key
        .map(ScalarValue::as_i64)
        .transpose()
        .map_err(scalar::Error::from)?
    {
        Some(Some(n)) => n,
        Some(None) => return Ok(ScalarValue::bigint(0)),
        _ => return Err(R::invalid_row()),
    };
    if cache.get().is_none() {
        let keys = integer_keys(reader, table, slot, control, memory)?;
        let _ = cache.set(keys);
    }
    if let Some(Some(keys)) = cache.get() {
        return Ok(ScalarValue::bigint(keys.contains(key).into()));
    }
    let table = reader.prepare(table)?;
    let mut rows = reader.scan(&table, ScanBounds::Full)?;
    while let Some(row) = rows.advance()? {
        control.check()?;
        match row
            .value(slot.0, &sql_types::Oid::INT8.sql_type())
            .and_then(|v| v.as_i64())
            .map_err(scalar::Error::from)?
        {
            Some(n) if n == key => return Ok(ScalarValue::bigint(1)),
            Some(_) | None => {}
        }
    }
    Ok(ScalarValue::bigint(0))
}

type FirstEntry = (i64, usize, Option<i64>);
pub(super) struct FirstRows {
    entries: Vec<FirstEntry>,
    _memory: Reservation,
}

pub(super) fn first_integer<R: StatementReader>(
    cache: &std::cell::OnceCell<Option<FirstRows>>,
    reader: &R,
    table: &R::Table,
    evaluate_key: impl FnOnce() -> Result<ScalarValue, scalar::Error>,
    inner: scalar::InputSlot,
    output: scalar::InputSlot,
    control: ExecContext<'_>,
    memory: &MemoryBudget,
) -> Result<ScalarValue, R::Error> {
    let evaluate = || -> Result<_, R::Error> { Ok(evaluate_key()?.as_i64().map_err(scalar::Error::from)?) };
    if let Some(Some(rows)) = cache.get() {
        if rows.entries.is_empty() {
            return Ok(ScalarValue::NULL);
        }
        return Ok(evaluate()?.map_or(ScalarValue::NULL, |key| rows.get(key)));
    }
    let mut entries: Vec<FirstEntry> = Vec::new();
    let mut reservation = memory.reserve();
    let storage = reader.prepare(table)?;
    let mut rows = reader.scan(&storage, ScanBounds::Full)?;
    // An empty scan must not evaluate a possibly failing outer expression.
    let mut evaluate = Some(evaluate);
    let mut needle = None;
    while let Some(row) = rows.advance()? {
        control.check()?;
        if let Some(once) = evaluate.take() {
            needle = once()?;
        }
        let Some(key) = needle else {
            return Ok(ScalarValue::NULL);
        };
        let id = match row
            .value(inner.0, &sql_types::Oid::INT8.sql_type())
            .and_then(|v| v.as_i64())
            .map_err(scalar::Error::from)?
        {
            Some(n) => n,
            None => continue,
        };
        let value = match row
            .value(output.0, &sql_types::Oid::INT8.sql_type())
            .and_then(|v| v.as_i64())
            .map_err(scalar::Error::from)?
        {
            Some(n) => Some(n),
            None => None,
        };
        if cache.get().is_none() && entries.len() == entries.capacity() {
            let allocated = entries.try_reserve(1).is_ok();
            let bytes = entries.capacity().saturating_mul(size_of::<FirstEntry>());
            if !allocated || bytes > control.memory_budget_bytes() / 4 || reservation.resize(bytes).is_err() {
                let _ = cache.set(None);
                if let Some((_, _, found)) = entries.iter().find(|(k, _, _)| *k == key) {
                    return Ok(found.map_or(ScalarValue::NULL, ScalarValue::bigint));
                }
                entries = Vec::new();
                reservation.resize(0)?;
            }
        }
        if cache.get().is_none() {
            entries.push((id, entries.len(), value));
        } else if id == key {
            return Ok(value.map_or(ScalarValue::NULL, ScalarValue::bigint));
        }
    }
    if cache.get().is_some() {
        return Ok(ScalarValue::NULL);
    }
    // Preserve original scan order among equal keys.
    entries.sort_unstable_by_key(|(key, order, _)| (*key, *order));
    let rows = FirstRows {
        entries,
        _memory: reservation,
    };
    let result = needle.map_or(ScalarValue::NULL, |key| rows.get(key));
    let _ = cache.set(Some(rows));
    Ok(result)
}

impl FirstRows {
    fn get(&self, key: i64) -> ScalarValue {
        let at = self.entries.partition_point(|(k, _, _)| *k < key);
        self.entries
            .get(at)
            .filter(|(k, _, _)| *k == key)
            .and_then(|(_, _, value)| *value)
            .map_or(ScalarValue::NULL, ScalarValue::bigint)
    }
}

pub(super) struct IntegerKeys {
    keys: Vec<i64>,
    _memory: Reservation,
}

impl IntegerKeys {
    pub(super) fn contains(&self, value: i64) -> bool {
        self.keys.binary_search(&value).is_ok()
    }
}

/// WHERE x = ANY(...) never accepts UNKNOWN. NULL keys can be discarded.
/// Fall back to scanning on memory pressure without retaining a partial set.
pub(super) fn integer_keys<R: StatementReader>(
    reader: &R,
    table: &R::Table,
    slot: scalar::InputSlot,
    control: ExecContext<'_>,
    memory: &MemoryBudget,
) -> Result<Option<IntegerKeys>, R::Error> {
    let storage = reader.prepare(table)?;
    let mut rows = reader.scan(&storage, ScanBounds::Full)?;
    let mut keys = Vec::<i64>::new();
    let mut reservation = memory.reserve();
    while let Some(row) = rows.advance()? {
        control.check()?;
        let value = match row
            .value(slot.0, &sql_types::Oid::INT8.sql_type())
            .and_then(|v| v.as_i64())
            .map_err(scalar::Error::from)?
        {
            Some(value) => value,
            None => continue,
        };
        if keys.len() == keys.capacity() {
            let target = keys.len().saturating_mul(2).max(16);
            if reservation
                .resize(target.saturating_mul(size_of::<i64>()))
                .is_err()
                || keys.try_reserve_exact(target - keys.len()).is_err()
                || reservation
                    .resize(keys.capacity().saturating_mul(size_of::<i64>()))
                    .is_err()
            {
                return Ok(None);
            }
        }
        keys.push(value);
    }
    keys.sort_unstable();
    keys.dedup();
    Ok(Some(IntegerKeys {
        keys,
        _memory: reservation,
    }))
}

pub(super) struct Lookup {
    entries: Vec<Entry>,
    ranges: Vec<std::ops::Range<usize>>,
    _memory: Reservation,
}

impl Lookup {
    fn reset<E: From<Error>>(&mut self, left: &[ScalarValue], slots: &[scalar::InputSlot]) -> Result<(), E> {
        self.ranges.clear();
        for slot in slots {
            let value = left.get(slot.0).ok_or(Error::MissingInput)?;
            if let Some(key) = value.as_i64().map_err(Error::from)? {
                let lo = self.entries.partition_point(|v| v.0 < key);
                let hi = self.entries.partition_point(|v| v.0 <= key);
                if lo != hi && !self.ranges.iter().any(|r| r.start == lo) {
                    self.ranges.push(lo..hi);
                }
            }
        }
        Ok(())
    }

    fn next(&mut self) -> Option<Row> {
        let range = self
            .ranges
            .iter_mut()
            .filter(|r| r.start < r.end)
            .min_by_key(|r| self.entries[r.start].1)?;
        Some(self.entries[range.next()?].2.clone())
    }
    /// Secondary ordering by original position preserves duplicate order.
    /// A failed reservation drops all retained rows before the normal rescan.
    fn build<R: StatementReader>(
        reader: &R,
        table: &R::Table,
        inner: scalar::InputSlot,
        control: ExecContext<'_>,
        memory: &MemoryBudget,
    ) -> Result<Option<Self>, R::Error> {
        let storage = reader.prepare(table)?;
        let mut entries = Vec::new();
        let mut layout = None;
        let mut reservation = memory.reserve();
        let mut retained = 0usize;
        let mut complete = true;
        let mut rows = reader.scan(&storage, ScanBounds::Full)?;
        while let Some(row) = rows.advance()? {
            control.check()?;
            let key = match row
                .value(inner.0, &sql_types::Oid::INT8.sql_type())
                .and_then(|v| v.as_i64())
                .map_err(scalar::Error::from)?
            {
                Some(n) => n,
                None => continue,
            };
            let columns = layout.get_or_insert_with(|| R::layout(&storage).clone());
            let values = row.into_row_values(columns).map_err(scalar::Error::from)?;
            retained = retained.saturating_add(row_bytes(&values));
            if entries.len() == entries.capacity() && entries.try_reserve(1).is_err() {
                complete = false;
                break;
            }
            let bytes = retained
                .saturating_add(columns.heap_bytes())
                .saturating_add(entries.capacity().saturating_mul(size_of::<Entry>()));
            if bytes > control.memory_budget_bytes() / 4 || reservation.resize(bytes).is_err() {
                complete = false;
                break;
            }
            entries.push((key, entries.len(), values));
        }
        drop(rows);
        if !complete {
            return Ok(None);
        }
        entries.sort_unstable_by_key(|(key, order, _)| (*key, *order));
        Ok(Some(Self {
            entries,
            ranges: Vec::new(),
            _memory: reservation,
        }))
    }
}

pub(super) enum Rescan {
    /// RIGHT/FULL already retain rows and match flags in the join.
    Once,
    Replay,
    Correlated,
}

/// An independent subplan may need replay. Cache only rows already demanded
/// by a probe, and continue the child on the first miss. Correlated inputs
/// are restarted for a new outer row, never for a new FETCH.
pub(super) enum Input<E> {
    Table {
        rows: Option<OwnedScan<E>>,
        lookup: Option<Option<Lookup>>,
    },
    Query {
        root: Box<PlanState<E>>,
        rescan: Rescan,
        started: bool,
        cache: Vec<Row>,
        charge: Reservation,
        position: usize,
        done: bool,
    },
}

impl<E: Send + From<ReadInterruption> + From<Error> + From<crate::MemoryLimit> + 'static> Input<E> {
    pub fn new<T, I>(inner: &Inner<T, I>, mut rescan: Rescan, memory: &MemoryBudget) -> Self {
        match inner {
            Inner::Table(_) => Self::Table {
                rows: None,
                lookup: None,
            },
            Inner::Query(plan) => {
                if let PhysicalNode::FunctionScan { function, .. } = &plan.root {
                    function.visit_inputs(&mut |_| rescan = Rescan::Correlated);
                }
                Self::Query {
                    root: PlanState::start(&plan.root, memory),
                    rescan,
                    started: false,
                    cache: Vec::new(),
                    charge: memory.reserve(),
                    position: 0,
                    done: false,
                }
            }
        }
    }

    pub fn rewind(&mut self) {
        match self {
            Self::Table { rows, .. } => *rows = None,
            Self::Query { position, .. } => *position = 0,
        }
    }

    pub fn one<R: StatementReader<Error = E>>(
        &mut self,
        inner: &Inner<R::Table, R::Index>,
        ctx: &Context<'_, R>,
    ) -> Result<Option<Row>, E> {
        Ok(self
            .read(inner, ctx, &[], None, None, false, NonZeroUsize::MIN)?
            .and_then(|mut batch| batch.pop()))
    }

    pub fn read<R: StatementReader<Error = E>>(
        &mut self,
        inner: &Inner<R::Table, R::Index>,
        ctx: &Context<'_, R>,
        left: &[ScalarValue],
        key: Option<&ScalarValue>,
        keys: Option<&(Vec<scalar::InputSlot>, scalar::InputSlot)>,
        restart: bool,
        max: NonZeroUsize,
    ) -> Batch<E> {
        let reader = ctx.reader;
        ctx.control.check()?;
        match (self, inner) {
            (Self::Table { rows, lookup }, Inner::Table(table)) => {
                if let Some((slots, slot)) = keys {
                    if lookup.is_none() {
                        *lookup = Some(Lookup::build(reader, table, *slot, ctx.control, ctx.memory)?);
                    }
                    if let Some(Some(map)) = lookup {
                        if restart {
                            map.reset::<E>(left, slots)?;
                        }
                        return Scan(|| Ok(map.next())).next_batch(max);
                    }
                }
                if restart || rows.is_none() {
                    let bounds = match key {
                        None => ScanBounds::Full,
                        Some(value) => {
                            ScanBounds::PrimaryKey(value.as_i64().ok().flatten().ok_or_else(R::invalid_row)?)
                        }
                    };
                    *rows = Some(reader.resume_scan(table, None, bounds)?);
                }
                let rows = rows.as_mut().unwrap();
                Scan(|| {
                    ctx.control.check()?;
                    rows.next().transpose()
                })
                .next_batch(max)
            }
            (
                Self::Query {
                    root,
                    rescan,
                    started,
                    cache,
                    charge,
                    position,
                    done,
                },
                Inner::Query(plan),
            ) => {
                if restart {
                    *position = 0;
                    if matches!(rescan, Rescan::Correlated) && *started {
                        *root = PlanState::start(&plan.root, ctx.memory);
                        *done = false;
                    }
                }
                if *position < cache.len() {
                    let end = position.saturating_add(max.get()).min(cache.len());
                    let result = cache[*position..end].to_vec();
                    *position = end;
                    return Ok(Some(result));
                }
                if *done {
                    return Ok(None);
                }
                *started = true;
                let combined;
                let mut eval = ctx.eval;
                if matches!(rescan, Rescan::Correlated) {
                    eval.outer = Some(if let Some(parent) = ctx.eval.outer {
                        combined = [parent, left].concat();
                        &combined
                    } else {
                        left
                    });
                }
                let inner_ctx = Context {
                    inputs: Inputs::new(ctx.inputs.parameters),
                    eval,
                    reader,
                    control: ctx.control,
                    memory: ctx.memory,
                };
                let batch = root.next(&plan.root, &inner_ctx, &mut None, max)?;
                if let Some(rows) = &batch {
                    if matches!(rescan, Rescan::Replay) {
                        for row in rows {
                            charge.reserve_slot(cache)?;
                            charge.grow(row_bytes(row))?;
                            cache.push(row.clone());
                        }
                        *position += rows.len();
                    }
                } else {
                    **root = PlanState::Empty;
                    *done = true;
                }
                Ok(batch)
            }
            _ => Err(R::invalid_row()),
        }
    }
}
