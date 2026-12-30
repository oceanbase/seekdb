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
use crate::operator::memory::Reservation;
use physical_plan::{Inner, RecordKey};

fn record_key(value: &ScalarValue, key: RecordKey) -> Result<Option<i64>, physical_expr::Error> {
    physical_expr::record::field(value.clone(), key.field, key.ty.sql_type())?.as_i64().map_err(Into::into)
}

type Entry = (i64, usize, Vec<ScalarValue>);

/// A portal outlives the storage reader used for the build phase. Retain
/// only owned build rows or reopen the same table after a budget fallback.
pub(super) enum Suspended {
    Rescan,
    Buffer(std::sync::Arc<Vec<Row>>, Reservation),
    Lookup {
        entries: std::sync::Arc<Vec<Entry>>,
        buckets: std::collections::HashMap<i64, std::ops::Range<usize>>,
        _memory: Reservation,
    },
}

impl Suspended {
    pub(super) fn probe<R: ResumableReader>(
        &self, reader: &R, table: &R::Table, bounds: ScanBounds<'_>,
        memory: &MemoryBudget, left: &[ScalarValue], slots: &[physical_expr::InputSlot],
    ) -> Result<OwnedScan<R::Error>, R::Error> {
        match self {
            Self::Rescan => reader.resume_scan(memory, table, None, bounds),
            Self::Buffer(rows, _held) => {
                let rows = rows.clone();
                Ok(Box::new((0..rows.len()).map(move |i| Ok(rows[i].clone()))))
            }
            Self::Lookup { entries, buckets, .. } => {
                let mut matches = Vec::new();
                for slot in slots {
                    let key = left.get(slot.0).ok_or_else(R::invalid_row)?.as_i64().map_err(physical_expr::Error::from)?;
                    if let Some(range) = key.and_then(|key| buckets.get(&key)) {
                        if !matches.contains(range) { matches.push(range.clone()); }
                    }
                }
                let rows = entries.clone();
                // Merge matching ranges in the original scan order.
                Ok(Box::new(std::iter::from_fn(move || {
                    let range = matches.iter_mut().filter(|range| range.start < range.end)
                        .min_by_key(|range| rows[range.start].1)?;
                    Some(Ok(rows[range.next()?].2.clone()))
                })))
            }
        }
    }
}

type SavedFunction = std::cell::OnceCell<(std::sync::Arc<Vec<Row>>, Reservation)>;

pub(super) enum Prepared<'a, S> {
    Table(S, Option<crate::operator::ScanOwner<'a>>),
    Lookup {
        outer: &'a [physical_expr::InputSlot],
        field: Option<RecordKey>,
        layout: RowLayout,
        entries: Vec<Entry>,
        buckets: std::collections::HashMap<i64, std::ops::Range<usize>>,
        _memory: Reservation,
    },
    Function(
        &'a RowLayout,
        &'a [physical_plan::RangeFunction],
        bool,
        &'a MemoryBudget,
        Vec<Option<SavedFunction>>,
    ),
    Buffered {
        layout: RowLayout,
        values: Vec<Vec<ScalarValue>>,
        _memory: Reservation,
    },
    Rows {
        layout: &'a RowLayout,
        values: Vec<Vec<ScalarValue>>,
        _memory: Reservation,
    },
    /// The rows that fit the memory budget, then the rest in insertion
    /// order in one temporary file. Every scan reads the file from the
    /// start; key lookups fall back to scans.
    Spilled {
        layout: RowLayout,
        prefix: Vec<Vec<ScalarValue>>,
        partition: std::cell::RefCell<crate::operator::spill::SpillPartition>,
        codec: crate::operator::spill::RowCodec,
        _memory: Reservation,
    },
}

pub(super) fn prepare<'a, R: StatementReader>(
    inner: &'a Inner<R::Table, R::Index>,
    inputs: Inputs<'_>,
    reader: &R,
    control: ExecContext<'a>,
    eval: EvalContext<'_>,
    memory: &'a MemoryBudget,
    owner: &physical_plan::Operator<R::Table, R::Index>,
) -> Result<Prepared<'a, R::Storage>, R::Error> {
    match inner {
        Inner::Table(table) => Ok(Prepared::Table(reader.prepare(table)?, control.metrics.map(|metrics| metrics.scan_owner(owner)))),
        Inner::Query(plan) => {
            if let Some((functions, ordinality)) = plan.root.parameterized_function() {
                return Ok(Prepared::Function(
                    &plan.output,
                    functions,
                    ordinality,
                    memory,
                    functions
                        .iter()
                        .map(|f| (!f.has_inputs()).then(SavedFunction::new))
                        .collect(),
                ));
            }
            materialize(plan, inputs, reader, control, eval, memory)
        }
    }
}

// Only uncorrelated inner plans may be drained before probing starts.
pub(super) fn materialize<'a, R: StatementReader>(
    plan: &'a PhysicalPlan<R::Table, R::Index>,
    inputs: Inputs<'_>,
    reader: &R,
    control: ExecContext<'_>,
    eval: EvalContext<'_>,
    memory: &'a MemoryBudget,
) -> Result<Prepared<'a, R::Storage>, R::Error> {
    let mut reservation = memory.reserve();
    let mut values = Vec::new();
    // Rows past the budget go to one temporary file, after the rows already
    // in memory, so the input order survives.
    let codec = crate::operator::spill::RowCodec::new(plan.output.clone());
    let mut spilled: Option<crate::operator::spill::SpillPartition> = None;
    instantiate(
        &plan.root,
        inputs.subquery(),
        reader,
        control,
        eval,
        memory,
        &mut |input| {
            while let Some(batch) = input(NonZeroUsize::new(64).unwrap())? {
                control.check()?;
                for row in batch {
                    if spilled.is_none() && reservation.grow(row_bytes(&row)).is_ok() {
                        values.push(row);
                        continue;
                    }
                    let file = match spilled.as_mut() {
                        Some(file) => file,
                        None => {
                            let (Some(store), Some(quota)) = (memory.spill_store.as_ref(), memory.spill.as_ref()) else {
                                return Err(crate::operator::MemoryLimit.into());
                            };
                            spilled.insert(store.create_partition(quota)?)
                        }
                    };
                    file.append_row(&codec, &row)?;
                }
            }
            Ok(())
        },
    )?;
    match spilled {
        None => Ok(Prepared::Rows { layout: &plan.output, values, _memory: reservation }),
        Some(mut partition) => {
            partition.finish_writes()?;
            Ok(Prepared::Spilled {
                layout: plan.output.clone(),
                prefix: values,
                partition: std::cell::RefCell::new(partition),
                codec,
                _memory: reservation,
            })
        }
    }
}

use crate::operator::reader::{Invocation, LoopEnd};

fn open_probe<'a, 'm: 'a, R: StatementReader>(
    reader: &'a R, storage: &'a R::Storage,
    scan: &'m Operator<R::Table, R::Index>, control: ExecContext<'m>,
) -> Result<(R::Cursor<'a>, Option<Invocation<'m, R::Table, R::Index>>), R::Error> {
    if let Some(metrics) = control.metrics {
        let cursor = reader.measured_scan(storage, ScanBounds::Full, metrics.scan_owner(scan))?;
        Ok((cursor, Some(Invocation::new(metrics, scan))))
    } else {
        Ok((reader.scan(storage, ScanBounds::Full)?, None))
    }
}

/// Hash a small, restricted outer input and probe it in inner scan order.
/// Removing a bucket on its first match emits each outer tuple exactly
/// once, even for duplicate inner keys. If the estimate was optimistic,
/// replay the buffered prefix through the regular membership probe.
pub(super) fn right_semi_join<R: StatementReader>(
    child: &mut Pull<'_, R::Error>, reader: &R, node: &Operator<R::Table, R::Index>,
    owner: &Operator<R::Table, R::Index>, outer: physical_expr::InputSlot, inner: physical_expr::InputSlot, control: ExecContext<'_>,
    reservation: &mut Reservation,
) -> Result<(std::collections::VecDeque<Vec<ScalarValue>>, bool), R::Error> {
    let Operator::Scan { table, .. } = node else { return Err(R::invalid_row()) };
    if !reader.cacheable(table) {
        return Ok((std::collections::VecDeque::new(), false));
    }
    const MAX_BUILD: usize = 1024;
    let mut rows = std::collections::VecDeque::new();
    while let Some(batch) = child(NonZeroUsize::new(64).unwrap())? {
        control.check()?;
        let bytes = batch.iter().fold(0usize, |n, row| n.saturating_add(row_bytes(row)).saturating_add(160));
        rows.extend(batch);
        if rows.len() > MAX_BUILD || reservation.grow(bytes).is_err() {
            if let Some(metrics) = control.metrics {
                metrics.record_build(owner, rows.len() as u64, None);
            }
            return Ok((rows, false));
        }
    }
    let total = rows.len();
    let mut buckets = std::collections::HashMap::<i64, Vec<_>>::new();
    while let Some(row) = rows.pop_front() {
        let value = row.get(outer.0).ok_or_else(R::invalid_row)?.as_i64().map_err(physical_expr::Error::from)?;
        if let Some(key) = value { buckets.entry(key).or_default().push(row); }
    }
    if let Some(metrics) = control.metrics {
        let stored = buckets.values().map(Vec::len).sum();
        metrics.record_build(owner, total as u64, Some(stored));
    }
    if !buckets.is_empty() {
        let storage = reader.prepare(table)?;
        let (mut scan, mut read) = open_probe(reader, &storage, node, control)?;
        while let Some(row) = Invocation::row(&mut read, || scan.advance())? {
            control.check()?;
            let key = row.value(inner.0, &sql_types::Oid::INT8.sql_type())
                .and_then(|v| v.as_i64()).map_err(physical_expr::Error::from)?;
            if let Some(matches) = key.and_then(|k| buckets.remove(&k)) {
                rows.extend(matches.into_iter().rev());
                if buckets.is_empty() { break; }
            }
        }
    }
    if let Some(metrics) = control.metrics {
        metrics.record_probes(node, crate::operator::ProbeStats { loops: 1, rows: rows.len() as u64 });
    }
    Ok((rows, true))
}

pub(super) fn exists<'a, R: StatementReader>(
    cache: Option<&std::cell::OnceCell<Option<NumericKeys>>>,
    reader: &R,
    node: &Operator<R::Table, R::Index>,
    inputs: Inputs<'_>,
    key: Option<&ScalarValue>,
    slot: physical_expr::InputSlot,
    control: ExecContext<'_>,
    memory: &'a MemoryBudget,
) -> Result<ScalarValue, R::Error> {
    let Operator::Scan { table, access } = node else { return Err(R::invalid_row()) };
    let key = match key.map(ScalarValue::as_i64).transpose().map_err(physical_expr::Error::from)? {
        Some(Some(n)) => n,
        Some(None) => return Ok(ScalarValue::bigint(0)),
        _ => return Err(R::invalid_row()),
    };
    let cache = cache.filter(|_| reader.cacheable(table));
    if let Some(cache) = cache.filter(|cache| cache.get().is_none()) {
        let mut read = control.metrics.map(|_| 0u64);
        let keys = if matches!(access, ScanAccess::Secondary { .. }) {
            let mut reservation = memory.reserve();
            let mut keys = std::collections::HashSet::new();
            let mut complete = false;
            super::scan(node, inputs, reader, control, None, &mut |pull| {
                while let Some(batch) = pull(NonZeroUsize::new(256).unwrap())? {
                    if let Some(rows) = &mut read { *rows += batch.len() as u64; }
                    for row in batch {
                        control.check()?;
                        let Some(value) = row.get(slot.0).ok_or_else(R::invalid_row)?
                            .as_i64().map_err(physical_expr::Error::from)? else { continue };
                        if !insert_key(&mut keys, &mut reservation, value) { return Ok(()); }
                    }
                }
                complete = true;
                Ok(())
            })?;
            complete.then_some(NumericKeys { keys, has_null: false, _memory: reservation })
        } else {
            let owner = control.metrics.map(|metrics| metrics.scan_owner(node));
            let storage = Prepared::Table(reader.prepare(table)?, owner);
            storage.integer_keys(reader, slot, control, memory, read.as_mut())?
        };
        if let (Some(metrics), Some(rows)) = (control.metrics, read) {
            metrics.record(node, rows, if keys.is_some() { LoopEnd::Exhausted } else { LoopEnd::Stopped });
            metrics.record_build(node, rows, keys.as_ref().map(|k| k.keys.len()));
        }
        let _ = cache.set(keys);
    }
    if let Some(Some(keys)) = cache.and_then(|cache| cache.get()) {
        return Ok(ScalarValue::bigint(keys.contains(key).into()));
    }
    let table = reader.prepare(table)?;
    let (mut rows, mut read) = open_probe(reader, &table, node, control)?;
    while let Some(row) = Invocation::row(&mut read, || rows.advance())? {
        control.check()?;
        match row.value(slot.0,&sql_types::Oid::INT8.sql_type()).and_then(|v|v.as_i64()).map_err(physical_expr::Error::from)? {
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

pub(super) fn integer_lookup<'a, R: StatementReader>(
    cache: &std::cell::OnceCell<Option<FirstRows>>,
    reader: &R,
    node: &Operator<R::Table, R::Index>,
    evaluate_key: impl FnOnce() -> Result<ScalarValue, physical_expr::Error>,
    inner: physical_expr::InputSlot,
    output: physical_expr::InputSlot,
    first_only: bool,
    control: ExecContext<'_>,
    memory: &'a MemoryBudget,
) -> Result<Option<ScalarValue>, R::Error> {
    let evaluate = || -> Result<_, R::Error> { Ok(evaluate_key()?.as_i64().map_err(physical_expr::Error::from)?) };
    if let Some(Some(rows)) = cache.get() {
        if rows.entries.is_empty() { return Ok(None); }
        return Ok(evaluate()?.map_or(Ok(None), |key| rows.get(key, first_only))?);
    }
    let mut entries: Vec<FirstEntry> = Vec::new();
    let mut reservation = memory.reserve();
    let Operator::Scan { table, .. } = node else { return Err(R::invalid_row()) };
    if !reader.cacheable(table) {
        let _ = cache.set(None);
    }
    let storage = reader.prepare(table)?;
    let (mut rows, mut read) = open_probe(reader, &storage, node, control)?;
    // An empty scan must not evaluate a possibly failing outer expression.
    let mut evaluate = Some(evaluate);
    let mut needle = None;
    // Track the requested key independently of the optional cache. If
    // memory runs out mid-scan, the first matching row is still retained.
    let mut found = None;
    while let Some(row) = Invocation::row(&mut read, || rows.advance())? {
        control.check()?;
        if let Some(once) = evaluate.take() {
            needle = once()?;
        }
        let Some(key) = needle else { return Ok(None) };
        let id = match row.value(inner.0,&sql_types::Oid::INT8.sql_type()).and_then(|v|v.as_i64()).map_err(physical_expr::Error::from)? {
            Some(n) => n,
            None => continue,
        };
        let value = match row.value(output.0,&sql_types::Oid::INT8.sql_type()).and_then(|v|v.as_i64()).map_err(physical_expr::Error::from)? {
            Some(n) => Some(n),
            None => None,
        };
        if id == key {
            if found.is_some() && !first_only { return Err(physical_expr::Error::SubqueryCardinality.into()); }
            found.get_or_insert(value);
        }
        if cache.get().is_none() && entries.len() == entries.capacity() {
            let allocated = entries.try_reserve(1).is_ok();
            let bytes = entries.capacity().saturating_mul(size_of::<FirstEntry>());
            if !allocated || bytes > control.memory_budget_bytes() / 4 || reservation.resize(bytes).is_err() {
                let _ = cache.set(None);
                entries = Vec::new();
                reservation.resize(0)?;
            }
        }
        if cache.get().is_none() {
            entries.push((id, entries.len(), value));
        } else if first_only && found.is_some() {
            break;
        }
    }
    let result = found.map(|v| v.map_or(ScalarValue::NULL, ScalarValue::bigint));
    if cache.get().is_some() { return Ok(result); }
    // Preserve original scan order among equal keys.
    entries.sort_unstable_by_key(|(key, order, _)| (*key, *order));
    let rows = FirstRows { entries, _memory: reservation };
    let _ = cache.set(Some(rows));
    Ok(result)
}

impl FirstRows {
    fn get(&self, key: i64, first_only: bool) -> Result<Option<ScalarValue>, physical_expr::Error> {
        let at = self.entries.partition_point(|(k, _, _)| *k < key);
        if !first_only && self.entries.get(at + 1).is_some_and(|(k, _, _)| *k == key) {
            return Err(physical_expr::Error::SubqueryCardinality);
        }
        Ok(self.entries.get(at).filter(|(k, _, _)| *k == key)
            .map(|(_, _, value)| value.map_or(ScalarValue::NULL, ScalarValue::bigint)))
    }
}

pub(super) struct TextKeys {
    pub(super) keys: std::collections::HashSet<Vec<u8>>,
    _memory: Reservation,
}

pub(super) use values::float_key;

fn insert_key(keys: &mut std::collections::HashSet<i64>, reservation: &mut Reservation, value: i64) -> bool {
    if keys.len() == keys.capacity() {
        let target = keys.len().saturating_mul(2).max(16);
        if reservation.resize(target.saturating_mul(24)).is_err()
            || keys.try_reserve(target - keys.len()).is_err()
        {
            return false;
        }
    }
    keys.insert(value);
    true
}

pub(super) struct NumericKeys {
    keys: std::collections::HashSet<i64>,
    has_null: bool,
    _memory: Reservation,
}

impl NumericKeys {
    pub(super) fn len(&self) -> usize {
        self.keys.len()
    }

    pub(super) fn contains(&self, value: i64) -> bool {
        self.keys.contains(&value)
    }

    pub(super) fn excludes(&self, key: Option<i64>) -> bool {
        // ALL over an empty set is true even when the left side is NULL.
        !self.has_null && (self.keys.is_empty() || key.is_some_and(|k| !self.contains(k)))
    }
}

impl<'m, S> Prepared<'m, S> {
    pub(super) fn reuse<R: StatementReader<Storage = S>>(
        self, reader: &R, strategy: physical_plan::InnerReuse, control: ExecContext<'_>, memory: &'m MemoryBudget,
        mut keep: impl FnMut(&[ScalarValue]) -> Result<bool, physical_expr::Error>,
    ) -> Result<Self, R::Error> {
        use physical_plan::InnerReuse;
        if strategy == InnerReuse::Scan { return Ok(self); }
        let Self::Table(storage, owner) = &self else { return Ok(self) };
        let layout = R::layout(storage).clone();
        let mut values = Vec::new();
        let mut reservation = memory.reserve();
        if strategy == InnerReuse::Materialize {
            let mut retained = layout.heap_bytes();
            let mut complete = true;
            let mut rows = match owner {
                Some(owner) => reader.measured_scan(storage, ScanBounds::Full, *owner)?,
                None => reader.scan(storage, ScanBounds::Full)?,
            };
            while let Some(row) = rows.advance()? {
                control.check()?;
                let row = row.into_row_values(&layout).map_err(physical_expr::Error::from)?;
                if !keep(&row)? { continue; }
                retained = retained.saturating_add(row_bytes(&row));
                // Each row owns a scalar allocation, and the outer Vec
                // also retains a (possibly spare) row header per slot.
                if values.try_reserve(1).is_err() {
                    complete = false;
                    break;
                }
                let bytes = retained.saturating_add(values.capacity().saturating_mul(size_of::<Vec<ScalarValue>>()));
                if bytes > InnerReuse::buffer_limit(control.memory_budget_bytes()) || reservation.resize(bytes).is_err() {
                    complete = false;
                    break;
                }
                values.push(row);
            }
            drop(rows);
            if !complete { return Ok(self); }
        }
        Ok(Self::Buffered { layout, values, _memory: reservation })
    }

    pub(super) fn with_record_lookup<R: StatementReader<Storage = S>>(
        self, outer: &'m RecordKey, inner: RecordKey, control: ExecContext<'_>,
    ) -> Result<Self, R::Error> {
        let Self::Rows { layout, values, mut _memory } = self else { return Ok(self) };
        // Charge the key, row index, bucket and temporary entry array
        // before taking ownership of any row. Fall back to a full scan.
        let mut entries = Vec::new();
        let mut buckets = std::collections::HashMap::new();
        let extra = values.len().saturating_mul(size_of::<Entry>() + 64).saturating_add(layout.heap_bytes());
        if extra > control.memory_budget_bytes() / 4 || entries.try_reserve_exact(values.len()).is_err()
            || buckets.try_reserve(values.len()).is_err() || _memory.grow(extra).is_err()
        {
            return Ok(Self::Rows { layout, values, _memory });
        }
        for (position, row) in values.into_iter().enumerate() {
            control.check()?;
            if let Some(key) = record_key(row.get(inner.input.0).ok_or_else(R::invalid_row)?, inner)? {
                entries.push((key, position, row));
            }
        }
        entries.sort_unstable_by_key(|(key, position, _)| (*key, *position));
        let mut start = 0;
        for group in entries.chunk_by(|a,b| a.0 == b.0) {
            buckets.insert(group[0].0, start..start + group.len());
            start += group.len();
        }
        Ok(Self::Lookup { outer: std::slice::from_ref(&outer.input), field: Some(*outer),
            layout: layout.clone(), entries, buckets, _memory })
    }

    /// Secondary ordering by original position preserves duplicate order.
    /// A failed reservation drops all retained rows before the normal rescan.
    pub(super) fn with_lookup<R: StatementReader<Storage = S>>(
        self,
        reader: &R,
        outer: &'m [physical_expr::InputSlot],
        inner: physical_expr::InputSlot,
        control: ExecContext<'_>,
        memory: &'m MemoryBudget,
        owner: &Operator<R::Table, R::Index>,
    ) -> Result<Self, R::Error> {
        if !matches!(self, Self::Table(..) | Self::Rows { .. }) {
            return Ok(self);
        };
        let mut scanned = 0;
        let finish = |storage, rows, stored| {
            if let Some(metrics) = control.metrics {
                metrics.record_build(owner, rows, stored);
            }
            Ok(storage)
        };
        let mut entries = Vec::new();
        let mut layout = None;
        let mut reservation = memory.reserve();
        let mut retained = 0usize;
        let mut complete = true;
        let mut rows = self.scan(reader, ScanBounds::Full, None)?;
        while let Some(row) = rows.advance()? {
            control.check()?;
            if control.metrics.is_some() { scanned += 1; }
            let key = match row.value(inner.0,&sql_types::Oid::INT8.sql_type()).and_then(|v|v.as_i64()).map_err(physical_expr::Error::from)? {
                Some(n) => n,
                None => continue,
            };
            let columns = layout.get_or_insert_with(|| self.layout::<R>().clone());
            let values=row.into_row_values(columns).map_err(physical_expr::Error::from)?;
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
            return finish(self, scanned, None);
        }
        entries.sort_unstable_by_key(|(key, order, _)| (*key, *order));
        let distinct = entries.chunk_by(|a, b| a.0 == b.0).count();
        let mut buckets = std::collections::HashMap::new();
        if reservation.grow(distinct.saturating_mul(64)).is_err() || buckets.try_reserve(distinct).is_err() {
            return finish(self, scanned, None);
        }
        let mut start = 0;
        for group in entries.chunk_by(|a, b| a.0 == b.0) {
            buckets.insert(group[0].0, start..start + group.len());
            start += group.len();
        }
        let stored = entries.len();
        finish(Self::Lookup {
            buckets, outer, field: None,
            layout: layout.unwrap_or_else(|| RowLayout::new(Vec::new())),
            entries,
            _memory: reservation,
        }, scanned, Some(stored))
    }

    /// Only used for equality ANY in a WHERE clause. A NULL inner
    /// value cannot make the predicate true. Discard an incomplete
    /// hash table when the statement budget runs out.
    pub(super) fn text_keys<'a, R: StatementReader<Storage = S>>(
        &self, reader: &R, slot: physical_expr::InputSlot, control: ExecContext<'_>, memory: &'a MemoryBudget, mut read: Option<&mut u64>,
    ) -> Result<Option<TextKeys>, R::Error> {
        let mut rows = self.scan(reader, ScanBounds::Full, None)?;
        let mut keys = std::collections::HashSet::new();
        let mut reservation = memory.reserve();
        let mut retained = 0usize;
        let ty = sql_types::Oid::TEXT.sql_type();
        while let Some(row) = rows.advance()? {
            control.check()?;
            if let Some(count) = read.as_deref_mut() { *count += 1; }
            let Some(value) = row.value(slot.0, &ty).and_then(|v| v.as_bytes()).map_err(physical_expr::Error::from)?
                else { continue };
            if keys.contains(value) { continue; }
            retained = retained.saturating_add(value.len()).saturating_add(64);
            if reservation.resize(retained).is_err() || keys.try_reserve(1).is_err() {
                return Ok(None);
            }
            keys.insert(value.to_vec());
        }
        Ok(Some(TextKeys { keys, _memory: reservation }))
    }

    /// WHERE x = ANY(...) never accepts UNKNOWN. NULL keys can be discarded.
    /// Fall back to scanning on memory pressure without retaining a partial set.
    pub(super) fn integer_keys<'a, R: StatementReader<Storage = S>>(
        &self,
        reader: &R,
        slot: physical_expr::InputSlot,
        control: ExecContext<'_>,
        memory: &'a MemoryBudget, read: Option<&mut u64>,
    ) -> Result<Option<NumericKeys>, R::Error> {
        self.numeric_keys(reader, slot, &sql_types::Oid::INT8.sql_type(), control, memory, read)
    }

    pub(super) fn numeric_keys<'a, R: StatementReader<Storage = S>>(
        &self, reader: &R, slot: physical_expr::InputSlot, ty: &sql_types::SqlType,
        control: ExecContext<'_>, memory: &'a MemoryBudget, mut read: Option<&mut u64>,
    ) -> Result<Option<NumericKeys>, R::Error> {
        let mut rows = self.scan(reader, ScanBounds::Full, None)?;
        let mut keys = std::collections::HashSet::new();
        let mut has_null = false;
        let mut reservation = memory.reserve();
        while let Some(row) = rows.advance()? {
            control.check()?;
            if let Some(count) = read.as_deref_mut() { *count += 1; }
            use values::ScalarValueView;
            let value = match row.value(slot.0, ty).map_err(physical_expr::Error::from)? {
                ScalarValueView::Null(_) => { has_null = true; continue; }
                ScalarValueView::Float32 { value, .. } => float_key(f64::from(value)),
                ScalarValueView::Float64 { value, .. } => float_key(value),
                v => v.as_i64().map_err(physical_expr::Error::from)?.ok_or_else(R::invalid_row)?,
            };
            if !insert_key(&mut keys, &mut reservation, value) { return Ok(None); }
        }
        Ok(Some(NumericKeys {
            keys,
            has_null,
            _memory: reservation,
        }))
    }

    pub(super) fn layout<R: StatementReader<Storage = S>>(&self) -> &RowLayout {
        match self {
            Self::Table(s, _) => R::layout(s),
            Self::Buffered { layout, .. } | Self::Lookup { layout, .. } => layout,
            Self::Rows { layout, .. } | Self::Function(layout, ..) => layout,
            Self::Spilled { layout, .. } => layout,
        }
    }
    pub(super) fn scan<'a, R: StatementReader<Storage = S>>(
        &'a self,
        reader: &'a R,
        bounds: ScanBounds,
        outer: Option<(&[ScalarValue], &[ScalarValue], EvalContext<'_>)>,
    ) -> Result<impl Cursor<Error = R::Error> + 'a, R::Error> {
        match self {
            Self::Table(storage, owner) => Ok(Rows::Scan(match owner {
                Some(owner) => reader.measured_scan(storage, bounds, *owner)?,
                None => reader.scan(storage, bounds)?,
            })),
            Self::Lookup {
                outer: slots,
                field,
                layout,
                entries, buckets,
                ..
            } => {
                let (left, _, _) = outer.ok_or_else(R::invalid_row)?;
                let matches = |slot: physical_expr::InputSlot| -> Result<&[Entry], R::Error> {
                    let value = left.get(slot.0).ok_or_else(R::invalid_row)?;
                    let key = match field {
                        Some(field) => record_key(value, *field)?,
                        None => value.as_i64().map_err(physical_expr::Error::from)?,
                    };
                    Ok(key.and_then(|k| buckets.get(&k)).map_or(&entries[..0], |range| &entries[range.clone()]))
                };
                if let [slot] = slots {
                    return Ok(Rows::Matches(layout, matches(*slot)?.iter()));
                }
                let mut ranges = Vec::with_capacity(slots.len());
                for slot in slots.iter() {
                    let range = matches(*slot)?;
                    if let Some(first) = range.first() {
                        // Repeated outer keys must not emit a row twice.
                        if !ranges.iter().any(|r: &&[Entry]| r[0].0 == first.0) {
                            ranges.push(range);
                        }
                    }
                }
                Ok(Rows::Union(layout, ranges))
            }
            Self::Function(layout, functions, ordinality, memory, saved) => {
                let (left, parameters, eval) = outer.ok_or_else(R::invalid_row)?;
                // Bound slots start with the enclosing query, then preceding
                // local FROM entries. Only correlated scans need both.
                let combined;
                let left = if let Some(parent) = eval.outer {
                    combined = [parent, left].concat();
                    &combined[..]
                } else {
                    left
                };
                let mut reserved = memory.reserve();
                let eval = EvalContext {
                    outer: Some(left),
                    ..eval
                };
                let rows = super::open_function_rows(functions, *ordinality, |i, function| {
                    let open = |charge: &mut Reservation| {
                        function
                            .expression
                            .evaluate_set_reserved(parameters, eval, &mut |bytes| {
                                charge.grow(bytes).is_ok()
                            })
                    };
                    let Some(cache) = &saved[i] else {
                        return open(&mut reserved);
                    };
                    if cache.get().is_none() {
                        let mut retained = memory.reserve();
                        let mut values = Vec::new();
                        let mut working = memory.reserve();
                        for row in open(&mut working)? {
                            let row = row?;
                            retained
                                .reserve_slot(&mut values)
                                .map_err(|_| physical_expr::Error::SpillMemory)?;
                            retained
                                .grow(row_bytes(&row))
                                .map_err(|_| physical_expr::Error::SpillMemory)?;
                            values.push(row);
                        }
                        cache
                            .set((std::sync::Arc::new(values), retained))
                            .map_err(|_| physical_expr::Error::InvalidRow)?;
                    }
                    let rows = cache.get().ok_or(physical_expr::Error::InvalidRow)?.0.clone();
                    Ok(Box::new((0..rows.len()).map(move |i| Ok(rows[i].clone()))))
                })?;
                Ok(Rows::Generated(layout, rows, None, reserved))
            }
            Self::Buffered { layout, values, .. } if matches!(bounds, ScanBounds::Full) => {
                Ok(Rows::Saved(layout, values.iter()))
            }
            Self::Rows { layout, values, .. } if matches!(bounds, ScanBounds::Full) => {
                Ok(Rows::Saved(layout, values.iter()))
            }
            Self::Spilled { layout, prefix, partition, codec, .. } if matches!(bounds, ScanBounds::Full) => {
                Ok(Rows::Spilled(SpillCursor {
                    prefix: prefix.iter(),
                    partition: partition.borrow_mut(),
                    codec: codec.clone(),
                    pos: 0,
                    buffer: Vec::new(),
                    buffer_start: 0,
                }))
            }
            _ => Err(R::invalid_row()),
        }
    }
}

enum Rows<'a, C> {
    Scan(C),
    Matches(&'a RowLayout, std::slice::Iter<'a, Entry>),
    Union(&'a RowLayout, Vec<&'a [Entry]>),
    Generated(&'a RowLayout, physical_expr::SetRows, Option<Vec<ScalarValue>>, Reservation),
    Saved(&'a RowLayout, std::slice::Iter<'a, Vec<ScalarValue>>),
    Spilled(SpillCursor<'a>),
}

/// One pass over a spilled materialization: the resident prefix, then the
/// file in insertion order. The partition is re-read from the start by
/// every scan; concurrent scans are impossible because the join probes
/// with one outer row at a time.
struct SpillCursor<'a> {
    prefix: std::slice::Iter<'a, Vec<ScalarValue>>,
    partition: std::cell::RefMut<'a, crate::operator::spill::SpillPartition>,
    codec: crate::operator::spill::RowCodec,
    pos: u64,
    // Read-ahead window; a nested loop rescans the file per outer row, so
    // one syscall per row would dominate the join.
    buffer: Vec<u8>,
    buffer_start: u64,
}

impl SpillCursor<'_> {
    fn next(&mut self) -> Result<Option<Vec<ScalarValue>>, physical_expr::Error> {
        if let Some(row) = self.prefix.next() {
            return Ok(Some(row.clone()));
        }
        let length = self.partition.length();
        if self.pos >= length {
            return Ok(None);
        }
        let len = {
            let header = self.resident(self.pos, 4, length)?;
            u32::from_le_bytes(header.try_into().map_err(|_| physical_expr::Error::InvalidRow)?) as u64
        };
        let end = self.pos.checked_add(4 + len).ok_or(physical_expr::Error::InvalidRow)?;
        if end > length {
            return Err(physical_expr::Error::InvalidRow);
        }
        let bytes = self.resident(self.pos + 4, len as usize, length)?.to_vec();
        let row = self.codec.decode(&bytes)?;
        self.pos = end;
        Ok(Some(row))
    }

    /// Borrow `[offset, offset + len)` through the read-ahead buffer.
    fn resident(&mut self, offset: u64, len: usize, length: u64) -> Result<&[u8], physical_expr::Error> {
        let end = offset + len as u64;
        if offset < self.buffer_start || end > self.buffer_start + self.buffer.len() as u64 {
            let want = (length - offset).min(crate::operator::spill::SPILL_BLOCK_SIZE as u64).max(len as u64) as usize;
            self.buffer
                .try_reserve_exact(want.saturating_sub(self.buffer.len()))
                .map_err(|_| physical_expr::Error::SpillMemory)?;
            self.buffer.resize(want, 0);
            self.partition.read_exact_at(offset, &mut self.buffer)?;
            self.buffer_start = offset;
        }
        let start = usize::try_from(offset - self.buffer_start).map_err(|_| physical_expr::Error::InvalidRow)?;
        self.buffer
            .get(start..start + len)
            .ok_or(physical_expr::Error::InvalidRow)
    }
}

impl<C: Cursor> Cursor for Rows<'_, C> where C::Error: From<physical_expr::Error> {
    type Error = C::Error;

    fn advance(&mut self) -> Result<Option<impl RowAccess + '_>, C::Error> {
        match self {
            Self::Union(layout, ranges) => {
                // Each distinct range is already ordered by original scan position.
                let next = ranges.iter_mut().filter(|r| !r.is_empty()).min_by_key(|r| r[0].1);
                Ok(next.map(|range| {
                    let (entry, rest) = range.split_first().expect("nonempty range");
                    *range = rest;
                    Item::Saved(layout, &entry.2)
                }))
            }
            Self::Matches(layout, rows) => {
                Ok(rows.next().map(|entry| Item::Saved(layout, &entry.2)))
            }
            Self::Scan(cursor) => Ok(cursor.advance()?.map(Item::Scan)),
            Self::Generated(layout, rows, current, _reservation) => {
                *current = rows.next().transpose()?;
                Ok(current.as_ref().map(|row| Item::Saved(layout, row)))
            }
            Self::Saved(layout, rows) => Ok(rows.next().map(|row| Item::Saved(layout, row))),
            Self::Spilled(cursor) => Ok(cursor.next()?.map(Item::Decoded)),
        }
    }
}

enum Item<'a, T> {
    Scan(T),
    Saved(&'a RowLayout, &'a [ScalarValue]),
    /// A row decoded from a spilled materialization; the codec already
    /// bound every value to the layout.
    Decoded(Vec<ScalarValue>),
}

impl<T: RowAccess> RowAccess for Item<'_, T> {
    // Keep value-specific descriptors (notably anonymous record[] layouts)
    // when a join materializes its inner input. A byte view loses them.
    fn into_row_values(self, layout: &RowLayout) -> Result<Vec<ScalarValue>, values::Error> {
        match self {
            Self::Decoded(row) => Ok(row),
            Self::Scan(row) => row.into_row_values(layout),
            Self::Saved(source, row) if source.len() == layout.len() && row.len() == layout.len() => {
                for (value, column) in row.iter().zip(layout.columns()) {
                    value.validate_type(&column.sql_type)?;
                }
                Ok(row.to_vec())
            }
            Self::Saved(..) => Err(values::Error::InvalidRow),
        }
    }

    fn column_count(&self) -> usize {
        match self {
            Self::Scan(row) => row.column_count(),
            Self::Saved(layout, _) => layout.len(),
            Self::Decoded(row) => row.len(),
        }
    }
    fn value<'a>(
        &'a self,
        slot: usize,
        declaration: &'a sql_types::SqlType,
    ) -> Result<values::ScalarValueView<'a>, values::Error> {
        match self {
            Self::Scan(row)=>row.value(slot,declaration),
            Self::Saved(_,row)=>row.get(slot).ok_or(values::Error::InvalidRow)?.view(declaration),
            Self::Decoded(row)=>row.get(slot).ok_or(values::Error::InvalidRow)?.view(declaration)
        }
    }
}
