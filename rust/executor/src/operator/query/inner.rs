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
use crate::operator::full_hash::ProbeIndex;
use crate::operator::memory::Reservation;
use std::collections::HashSet;
use std::borrow::Cow;
use physical_plan::{Inner, RecordKey};

/// Locate the disjoint inner ranges that can contain a match. A NULL
/// outer value cannot satisfy these strict comparisons, even in a left join.
pub(super) fn partition_bounds(
    method: &physical_plan::JoinMethod, row: &[ScalarValue],
) -> Result<ScanBounds<'static>, Error> {
    use sql_types::postgres::Comparison::*;
    let physical_plan::JoinMethod::PartitionLoop { outer, comparison, ranges } = method
        else { return Ok(ScanBounds::Full) };
    let Some(value) = row.get(outer.0).ok_or(Error::MissingInput)?.as_i64()? else {
        return Ok(ScanBounds::Leaves { start: 0, end: 0 });
    };
    let start = match comparison {
        Eq | Ge => ranges.partition_point(|&(_, last)| last < value),
        Gt => ranges.partition_point(|&(_, last)| last <= value),
        Lt | Le => 0,
        _ => return Err(Error::InvalidProgram),
    };
    let end = match comparison {
        Eq | Le => ranges.partition_point(|&(first, _)| first <= value),
        Lt => ranges.partition_point(|&(first, _)| first < value),
        _ => ranges.len(),
    };
    Ok(ScanBounds::Leaves { start, end })
}

fn record_key(value: &ScalarValue, key: RecordKey) -> Result<Option<i64>, physical_expr::Error> {
    physical_expr::record::field(value.clone(), key.field, key.ty.sql_type())?.as_i64().map_err(Into::into)
}

pub(super) enum LookupKey<'a> {
    Column(physical_expr::InputSlot),
    Expression(&'a physical_expr::PhysicalExpr, EvalContext<'a>),
}

type Entry = (i64, usize, Vec<ScalarValue>);
type Buckets = std::collections::HashMap<i64, std::ops::Range<usize>>;

// Equal keys are contiguous in scan order. When the optional hash index
// would exceed the target, probe the same ranges by binary search.
fn index_ranges(entries: &[Entry], memory: &mut Reservation) -> Option<Buckets> {
    let distinct = entries.chunk_by(|a, b| a.0 == b.0).count();
    let bytes = distinct.saturating_mul(64);
    if memory.exceeds_hash_target(bytes) || memory.grow(bytes).is_err() {
        return None;
    }
    let mut buckets = Buckets::new();
    if buckets.try_reserve(distinct).is_err() {
        memory.release(bytes);
        return None;
    }
    let mut start = 0;
    for group in entries.chunk_by(|a, b| a.0 == b.0) {
        buckets.insert(group[0].0, start..start + group.len());
        start += group.len();
    }
    Some(buckets)
}

fn lookup_range(entries: &[Entry], buckets: Option<&Buckets>, key: i64) -> Option<std::ops::Range<usize>> {
    if let Some(index) = buckets {
        return index.get(&key).cloned();
    }
    let start = entries.partition_point(|entry| entry.0 < key);
    let len = entries[start..].partition_point(|entry| entry.0 == key);
    (len > 0).then_some(start..start + len)
}

/// A portal outlives the storage reader used for the build phase. Retain
/// only owned build rows or reopen the same table after a budget fallback.
pub(super) enum Suspended {
    Rescan,
    Buffer(std::sync::Arc<Vec<Row>>, Reservation),
    Lookup {
        entries: std::sync::Arc<Vec<Entry>>,
        buckets: Option<Buckets>,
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
                    if let Some(range) = key.and_then(|key| lookup_range(entries, buckets.as_ref(), key)) {
                        if !matches.contains(&range) { matches.push(range); }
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
        buckets: Option<Buckets>,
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
                    reservation.reserve_slot(&mut values)?;
                    reservation.grow(row_bytes(&row))?;
                    values.push(row);
                }
            }
            Ok(())
        },
    )?;
    Ok(Prepared::Rows {
        layout: &plan.output,
        values,
        _memory: reservation,
    })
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
        if rows.len() > MAX_BUILD || reservation.grow(bytes).is_err() || reservation.exceeds_hash_target(0) {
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
            let mut keys = HashSet::new();
            let mut complete = false;
            super::scan(node, inputs, reader, control, None, &mut |pull| {
                while let Some(batch) = pull(NonZeroUsize::new(256).unwrap())? {
                    if let Some(rows) = &mut read { *rows += batch.len() as u64; }
                    for row in batch {
                        control.check()?;
                        let Some(value) = row.get(slot.0).ok_or_else(R::invalid_row)?
                            .as_i64().map_err(physical_expr::Error::from)? else { continue };
                        if !insert_key(&mut keys, &mut reservation, value, None) { return Ok(()); }
                    }
                }
                complete = true;
                Ok(())
            })?;
            complete.then(|| NumericKeys::new(keys, false, reservation))
        } else {
            let owner = control.metrics.map(|metrics| metrics.scan_owner(node));
            let storage = Prepared::Table(reader.prepare(table)?, owner);
            storage.integer_keys(reader, slot, control, memory, read.as_mut())?
        };
        if let (Some(metrics), Some(rows)) = (control.metrics, read) {
            metrics.record(node, rows, if keys.is_some() { LoopEnd::Exhausted } else { LoopEnd::Stopped });
            metrics.record_build(node, rows, keys.as_ref().map(NumericKeys::len));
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

impl<T: Ord + std::hash::Hash> ProbeIndex<HashSet<T>> {
    pub(super) fn len(&self) -> usize {
        match self {
            Self::Hashed(keys) => keys.len(),
            Self::Sorted(keys) => keys.len(),
        }
    }

    pub(super) fn is_empty(&self) -> bool { self.len() == 0 }

    pub(super) fn contains<Q: Ord + std::hash::Hash + ?Sized>(&self, key: &Q) -> bool
    where T: std::borrow::Borrow<Q> {
        match self {
            Self::Hashed(keys) => keys.contains(key),
            Self::Sorted(keys) => keys.binary_search_by(|value| value.borrow().cmp(key)).is_ok(),
        }
    }
}

pub(super) struct TextKeys {
    pub(super) keys: ProbeIndex<HashSet<Vec<u8>>>,
    _memory: Reservation,
}

pub(super) fn numeric_key(value: values::ScalarValueView<'_>) -> Result<Option<i64>, Error> {
    use values::ScalarValueView;
    match value {
        ScalarValueView::Null(_) => Ok(None),
        ScalarValueView::Float32 { value, .. } => Ok(Some(values::float_key(f64::from(value)))),
        ScalarValueView::Float64 { value, .. } => Ok(Some(values::float_key(value))),
        value => Ok(value.as_i64()?),
    }
}

fn insert_key(
    keys: &mut HashSet<i64>, reservation: &mut Reservation, value: i64, limit: Option<usize>,
) -> bool {
    if keys.len() == keys.capacity() {
        if keys.contains(&value) { return true; }
        let target = keys.len().saturating_mul(2).max(16);
        let bytes = target.saturating_mul(24);
        if limit.is_some_and(|limit| bytes > limit) || reservation.resize(bytes).is_err()
            || keys.try_reserve(target - keys.len()).is_err()
        {
            return false;
        }
    }
    keys.insert(value);
    true
}

pub(super) struct NumericKeys {
    keys: ProbeIndex<HashSet<i64>>,
    has_null: bool,
    _memory: Reservation,
}

impl NumericKeys {
    fn new(keys: HashSet<i64>, has_null: bool, mut memory: Reservation) -> Self {
        let keys = ProbeIndex::new(keys.len(), keys, memory.bytes(), &mut memory);
        Self { keys, has_null, _memory: memory }
    }

    pub(super) fn len(&self) -> usize {
        self.keys.len()
    }

    pub(super) fn is_empty(&self) -> bool {
        self.keys.is_empty() && !self.has_null
    }

    pub(super) fn contains(&self, value: i64) -> bool {
        self.keys.contains(&value)
    }

    pub(super) fn excludes(&self, key: Option<i64>) -> bool {
        // ALL over an empty set is true even when the left side is NULL.
        !self.has_null && (self.keys.is_empty() || key.is_some_and(|k| !self.contains(k)))
    }
}

/// A failed build discards the entire set. Rescan either a prepared input
/// or a query the planner has proved repeatable.
pub(super) enum QueryKeys {
    Unbuilt,
    Complete(NumericKeys),
    Rescan,
}

impl QueryKeys {
    /// The build is shared across outer rows. The computed key belongs to
    /// just this row and must stay lazy even if the build runs out of space.
    pub(super) fn test_numeric<R: StatementReader>(
        &mut self,
        storage: &Prepared<'_, R::Storage>,
        slot: physical_expr::InputSlot,
        any: bool,
        key: impl FnOnce() -> Result<Option<i64>, Error>,
        owner: &Operator<R::Table, R::Index>,
        context: Context<'_, R>,
        mut probes: Option<&mut crate::operator::ProbeStats>,
    ) -> Result<bool, R::Error> {
        let Context { reader, control, memory, .. } = context;
        let column = storage.layout::<R>().column(slot.0).ok_or_else(R::invalid_row)?;
        if matches!(self, Self::Unbuilt) {
            let mut read = control.metrics.map(|_| 0);
            let keys = storage.numeric_keys(reader, slot, &column.sql_type, control, memory, read.as_mut())?;
            if let (Some(metrics), Some(read)) = (control.metrics, read) {
                metrics.record_build(owner, read, keys.as_ref().map(NumericKeys::len));
            }
            *self = keys.map_or(Self::Rescan, Self::Complete);
        }
        if let Self::Complete(keys) = self {
            if keys.is_empty() { return Ok(!any); }
            let key = key()?;
            return Ok(if any { key.is_some_and(|k| keys.contains(k)) } else { keys.excludes(key) });
        }

        let mut rows = storage.scan(reader, ScanBounds::Full, None)?;
        if let Some(stats) = probes.as_deref_mut() { stats.loops += 1; }
        let mut next = || -> Result<_, R::Error> {
            control.check()?;
            let Some(row) = rows.advance()? else { return Ok(None) };
            if let Some(stats) = probes.as_deref_mut() { stats.rows += 1; }
            let value = row.value(slot.0, &column.sql_type).map_err(Error::from)?;
            Ok(Some(numeric_key(value)?))
        };
        let Some(first) = next()? else { return Ok(!any) };
        let Some(key) = key()? else { return Ok(false) };
        // WHERE accepts only TRUE. A NULL inner key rejects <> ALL but
        // cannot decide = ANY until a matching row is found.
        let mut value = first;
        loop {
            if value.map_or(!any, |value| value == key) { return Ok(any); }
            let Some(next_value) = next()? else { return Ok(!any) };
            value = next_value;
        }
    }

    pub(super) fn contains<R: StatementReader>(
        &mut self,
        key: i64,
        plan: &PhysicalPlan<R::Table, R::Index>,
        owner: &Operator<R::Table, R::Index>,
        context: Context<'_, R>,
    ) -> Result<bool, R::Error> {
        if let Self::Complete(keys) = self {
            return Ok(keys.contains(key));
        }
        let Context { inputs, reader, control, eval, memory } = context;
        let building = matches!(self, Self::Unbuilt);
        let mut cache = building.then(|| (HashSet::new(), memory.reserve()));
        let mut read = 0;
        let mut found = false;
        instantiate(&plan.root, inputs.subquery(), reader, control, eval, memory, &mut |input| {
            while let Some(batch) = input(NonZeroUsize::new(64).unwrap())? {
                for row in batch {
                    control.check()?;
                    read += 1;
                    let [value] = row.as_slice() else { return Err(Error::InvalidRow.into()) };
                    let Some(value) = value.as_i64().map_err(Error::from)? else { continue };
                    // Keep the first probe's answer independently of the build.
                    // On overflow, drop all retained keys and finish this probe
                    // from the same cursor, including matches before the overflow.
                    found |= value == key;
                    if let Some((keys, held)) = &mut cache {
                        if !insert_key(keys, held, value, memory.hash_target) {
                            cache = None;
                        }
                    }
                    if cache.is_none() && found {
                        return Ok(());
                    }
                }
            }
            Ok(())
        })?;
        if let Some(metrics) = control.metrics {
            if building {
                metrics.record_build(owner, read, cache.as_ref().map(|(keys, _)| keys.len()));
            } else {
                metrics.record_probes(owner, crate::operator::ProbeStats { loops: 1, rows: read });
            }
        }
        *self = match cache {
            Some((keys, held)) => Self::Complete(NumericKeys::new(keys, false, held)),
            None => Self::Rescan,
        };
        Ok(found)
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
        // Reserve the entry array before taking ownership of any row.
        let mut entries = Vec::new();
        let extra = values.len().saturating_mul(size_of::<Entry>()).saturating_add(layout.heap_bytes());
        if extra.saturating_add(values.len().saturating_mul(64)) > control.memory_budget_bytes() / 4
            || entries.try_reserve_exact(values.len()).is_err()
            || _memory.grow(extra).is_err()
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
        let buckets = index_ranges(&entries, &mut _memory);
        Ok(Self::Lookup { outer: std::slice::from_ref(&outer.input), field: Some(*outer),
            layout: layout.clone(), entries, buckets, _memory })
    }

    /// Secondary ordering by original position preserves duplicate order.
    /// A failed reservation drops all retained rows before the normal rescan.
    pub(super) fn with_lookup<R: StatementReader<Storage = S>>(
        self,
        reader: &R,
        outer: &'m [physical_expr::InputSlot],
        inner: LookupKey<'_>,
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
            let key = match inner {
                LookupKey::Column(slot) => row.value(slot.0, &sql_types::Oid::INT8.sql_type())
                    .and_then(|value| value.as_i64()).map_err(physical_expr::Error::from)?,
                LookupKey::Expression(expression, eval) => {
                    // A checked arithmetic error may never be reached (empty
                    // probe or early stop). Replay the original ON predicate
                    // in scan order so only a demanded pair raises the error.
                    let Ok(value) = expression.evaluate_row_with_parameters(&row, &[], eval) else {
                        control.check()?;
                        complete = false;
                        break;
                    };
                    value.as_i64().map_err(physical_expr::Error::from)?
                }
            };
            let Some(key) = key else { continue };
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
        let buckets = index_ranges(&entries, &mut reservation);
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
        let mut keys = HashSet::new();
        let mut reservation = memory.reserve();
        const ENTRY_BYTES: usize = 64;
        let mut retained = 0usize;
        let ty = sql_types::Oid::TEXT.sql_type();
        while let Some(row) = rows.advance()? {
            control.check()?;
            if let Some(count) = read.as_deref_mut() { *count += 1; }
            let Some(value) = row.value(slot.0, &ty).and_then(|v| v.as_bytes()).map_err(physical_expr::Error::from)?
                else { continue };
            if keys.contains(value) { continue; }
            retained = retained.saturating_add(value.len()).saturating_add(ENTRY_BYTES);
            if reservation.resize(retained).is_err() || keys.try_reserve(1).is_err() {
                return Ok(None);
            }
            keys.insert(value.to_vec());
        }
        let count = keys.len();
        let keys = ProbeIndex::new(count, keys, count * ENTRY_BYTES, &mut reservation);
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
        let mut keys = HashSet::new();
        let mut has_null = false;
        let mut reservation = memory.reserve();
        while let Some(row) = rows.advance()? {
            control.check()?;
            if let Some(count) = read.as_deref_mut() { *count += 1; }
            let value = row.value(slot.0, ty).map_err(physical_expr::Error::from)?;
            let Some(value) = numeric_key(value)? else {
                has_null = true;
                continue;
            };
            if !insert_key(&mut keys, &mut reservation, value, None) { return Ok(None); }
        }
        Ok(Some(NumericKeys::new(keys, has_null, reservation)))
    }

    pub(super) fn layout<R: StatementReader<Storage = S>>(&self) -> &RowLayout {
        match self {
            Self::Table(s, _) => R::layout(s),
            Self::Buffered { layout, .. } | Self::Lookup { layout, .. } => layout,
            Self::Rows { layout, .. } | Self::Function(layout, ..) => layout,
        }
    }
    pub(super) fn scan<'a, R: StatementReader<Storage = S>>(
        &'a self,
        reader: &'a R,
        bounds: ScanBounds,
        outer: Option<(&[ScalarValue], &'a [ScalarValue], EvalContext<'a>)>,
    ) -> Result<Rows<'a, R::Cursor<'a>>, R::Error> {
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
                    Ok(key.and_then(|k| lookup_range(entries, buckets.as_ref(), k)).map_or(&entries[..0], |range| &entries[range]))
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
                let left = if let Some(parent) = eval.outer {
                    std::borrow::Cow::Owned([parent, left].concat())
                } else {
                    std::borrow::Cow::Borrowed(left)
                };
                let mut reserved = memory.reserve();
                // A correlated scan belongs to this probe. Keep its input
                // slots alive across pulls, without caching the expanded rows.
                if let ([member], false, [None]) = (functions, *ordinality, saved.as_slice()) {
                    let context = EvalContext { outer: Some(&left), ..eval };
                    if let Some(mut stream) = member.expression.stream_json_rows(
                        &left, parameters, context, &mut |bytes| reserved.grow(bytes).is_ok(),
                    )? {
                        let slots = left.into_owned();
                        reserved.grow(size_of_val(slots.as_slice()))
                            .map_err(|_| physical_expr::Error::SpillMemory)?;
                        let rows = std::iter::from_fn(move || {
                            let context = EvalContext { outer: Some(&slots), ..eval };
                            stream.next_row(parameters, context).transpose()
                        });
                        return Ok(Rows::Generated(layout, Box::new(rows), reserved));
                    }
                }
                let eval = EvalContext {
                    outer: Some(&left),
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
                Ok(Rows::Generated(layout, rows, reserved))
            }
            Self::Buffered { layout, values, .. } if matches!(bounds, ScanBounds::Full) => {
                Ok(Rows::Saved(layout, values.iter()))
            }
            Self::Rows { layout, values, .. } if matches!(bounds, ScanBounds::Full) => {
                Ok(Rows::Saved(layout, values.iter()))
            }
            _ => Err(R::invalid_row()),
        }
    }
}

type GeneratedRows<'a> = Box<dyn Iterator<Item = Result<Row, physical_expr::Error>> + 'a>;

pub(super) enum Rows<'a, C> {
    Scan(C),
    Matches(&'a RowLayout, std::slice::Iter<'a, Entry>),
    Union(&'a RowLayout, Vec<&'a [Entry]>),
    Generated(&'a RowLayout, GeneratedRows<'a>, Reservation),
    Saved(&'a RowLayout, std::slice::Iter<'a, Vec<ScalarValue>>),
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
                    Item::Values(layout, Cow::Borrowed(&entry.2))
                }))
            }
            Self::Matches(layout, rows) => {
                Ok(rows.next().map(|entry| Item::Values(layout, Cow::Borrowed(&entry.2))))
            }
            Self::Scan(cursor) => Ok(cursor.advance()?.map(Item::Scan)),
            Self::Generated(layout, rows, _reservation) => {
                Ok(rows.next().transpose()?.map(|row| Item::Values(layout, Cow::Owned(row))))
            }
            Self::Saved(layout, rows) => Ok(rows.next().map(|row| Item::Values(layout, Cow::Borrowed(row)))),
        }
    }
}

enum Item<'a, T> {
    Scan(T),
    Values(&'a RowLayout, Cow<'a, [ScalarValue]>),
}

impl<T: RowAccess> RowAccess for Item<'_, T> {
    // Keep value-specific descriptors (notably anonymous record[] layouts)
    // when a join materializes its inner input. A byte view loses them.
    fn into_row_values(self, layout: &RowLayout) -> Result<Vec<ScalarValue>, values::Error> {
        match self {
            Self::Scan(row) => row.into_row_values(layout),
            Self::Values(source, row) if source.len() == layout.len() && row.len() == layout.len() => {
                for (value, column) in row.iter().zip(layout.columns()) {
                    value.validate_type(&column.sql_type)?;
                }
                Ok(row.into_owned())
            }
            Self::Values(..) => Err(values::Error::InvalidRow),
        }
    }

    fn column_count(&self) -> usize {
        match self {
            Self::Scan(row) => row.column_count(),
            Self::Values(layout, _) => layout.len(),
        }
    }
    fn value<'a>(
        &'a self,
        slot: usize,
        declaration: &'a sql_types::SqlType,
    ) -> Result<values::ScalarValueView<'a>, values::Error> {
        match self {
            Self::Scan(row)=>row.value(slot,declaration),
            Self::Values(_,row)=>row.get(slot).ok_or(values::Error::InvalidRow)?.view(declaration)
        }
    }
}
