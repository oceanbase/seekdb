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

pub(super) enum Prepared<'a, S> {
    Table(S),
    Rows(&'a RowLayout, SavedRows<'a>),
}

pub(super) struct SavedRows<'a> {
    pub(super) values: Vec<Vec<ScalarValue>>,
    _memory: Reservation<'a>,
}

pub(super) fn prepare<'a, R: StatementReader>(
    inner: &'a Inner<R::Table, R::Index>,
    parameters: &[ScalarValue],
    reader: &R,
    control: ExecContext<'_>,
    eval: EvalContext<'_>,
    memory: &'a MemoryBudget,
) -> Result<Prepared<'a, R::Storage>, R::Error> {
    match inner {
        Inner::Table(table) => Ok(Prepared::Table(reader.prepare(table)?)),
        Inner::Query(plan) => Ok(Prepared::Rows(
            plan.output(),
            materialize(
                plan,
                Evaluation {
                    parameters,
                    context: eval,
                },
                reader,
                control,
                memory,
            )?,
        )),
    }
}

pub(super) fn materialize<'a, R: StatementReader>(
    plan: &PhysicalPlan<R::Table, R::Index>,
    evaluation: Evaluation<'_>,
    reader: &R,
    control: ExecContext<'_>,
    memory: &'a MemoryBudget,
) -> Result<SavedRows<'a>, R::Error> {
    let mut reservation = memory.reserve();
    let mut values = Vec::new();
    run_query(plan, evaluation, reader, control, memory, None, |mut input| {
        let mut batch = RowBatch::new(NonZeroUsize::new(64).unwrap());
        while input.read_into(&mut batch)? {
            control.check()?;
            for row in batch.rows_mut() {
                reservation.grow(row_bytes(row))?;
                values.push(std::mem::take(row));
            }
        }
        Ok(())
    })?;
    Ok(SavedRows {
        values,
        _memory: reservation,
    })
}

pub(super) fn exists<'a, R: StatementReader>(
    cache: &std::cell::OnceCell<Option<IntegerKeys<'a>>>,
    reader: &R,
    table: &R::Table,
    key: Option<&ScalarValue>,
    slot: scalar::InputSlot,
    control: ExecContext<'_>,
    memory: &'a MemoryBudget,
) -> Result<ScalarValue, R::Error> {
    let key = match key.map(ScalarValue::as_i64).transpose().map_err(scalar::Error::from)? {
        Some(Some(n)) => n,
        Some(None) => return Ok(ScalarValue::bigint(0)),
        _ => return Err(R::invalid_row()),
    };
    if cache.get().is_none() {
        let storage = Prepared::Table(reader.prepare(table)?);
        let keys = storage.integer_keys(reader, slot, control, memory)?;
        let _ = cache.set(keys);
    }
    if let Some(Some(keys)) = cache.get() {
        return Ok(ScalarValue::bigint(keys.contains(key).into()));
    }
    let table = reader.prepare(table)?;
    let mut rows = reader.scan(&table, ScanBounds::Full)?;
    while let Some(row) = rows.advance()? {
        control.check()?;
        match row.value(slot.0,&sql_types::Oid::INT8.sql_type()).and_then(|v|v.as_i64()).map_err(scalar::Error::from)? {
            Some(n) if n == key => return Ok(ScalarValue::bigint(1)),
            Some(_) | None => {}
        }
    }
    Ok(ScalarValue::bigint(0))
}

type FirstEntry = (i64, usize, Option<i64>);
pub(super) struct FirstRows<'a> {
    entries: Vec<FirstEntry>,
    _memory: Reservation<'a>,
}

pub(super) fn first_integer<'a, R: StatementReader>(
    cache: &std::cell::OnceCell<Option<FirstRows<'a>>>,
    reader: &R,
    table: &R::Table,
    evaluate_key: impl FnOnce() -> Result<ScalarValue, scalar::Error>,
    inner: scalar::InputSlot,
    output: scalar::InputSlot,
    control: ExecContext<'_>,
    memory: &'a MemoryBudget,
) -> Result<ScalarValue, R::Error> {
    let evaluate = || -> Result<_, R::Error> { Ok(evaluate_key()?.as_i64().map_err(scalar::Error::from)?) };
    if let Some(Some(rows)) = cache.get() {
        if rows.entries.is_empty() { return Ok(ScalarValue::NULL); }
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
        let Some(key) = needle else { return Ok(ScalarValue::NULL) };
        let id = match row.value(inner.0,&sql_types::Oid::INT8.sql_type()).and_then(|v|v.as_i64()).map_err(scalar::Error::from)? {
            Some(n) => n,
            None => continue,
        };
        let value = match row.value(output.0,&sql_types::Oid::INT8.sql_type()).and_then(|v|v.as_i64()).map_err(scalar::Error::from)? {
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
    let rows = FirstRows { entries, _memory: reservation };
    let result = needle.map_or(ScalarValue::NULL, |key| rows.get(key));
    let _ = cache.set(Some(rows));
    Ok(result)
}

impl FirstRows<'_> {
    fn get(&self, key: i64) -> ScalarValue {
        let at = self.entries.partition_point(|(k, _, _)| *k < key);
        self.entries.get(at).filter(|(k, _, _)| *k == key)
            .and_then(|(_, _, value)| *value).map_or(ScalarValue::NULL, ScalarValue::bigint)
    }
}

pub(super) struct IntegerKeys<'a> {
    keys: Vec<i64>,
    _memory: Reservation<'a>,
}

impl IntegerKeys<'_> {
    pub(super) fn contains(&self, value: i64) -> bool {
        self.keys.binary_search(&value).is_ok()
    }
}

/// Keep the probe position as offsets into owned entries. A new outer key
/// replaces only the ranges, while a whole join rescan drops this lookup.
pub(super) struct Lookup<'a> {
    entries: Vec<Entry>,
    outer: &'a [scalar::InputSlot],
    ranges: Vec<std::ops::Range<usize>>,
    _memory: Reservation<'a>,
}

impl<'a> Lookup<'a> {
    /// A failed reservation drops all retained rows before the normal scan.
    pub(super) fn build<R: crate::ScanReader>(
        storage: &R::Storage,
        reader: &R,
        outer: &'a [scalar::InputSlot],
        inner: scalar::InputSlot,
        control: ExecContext<'_>,
        memory: &'a MemoryBudget,
    ) -> Result<Option<Self>, R::Error> {
        let mut entries = Vec::new();
        let mut reservation = memory.reserve();
        let mut ranges = Vec::new();
        if ranges.try_reserve_exact(outer.len()).is_err() {
            return Ok(None);
        }
        let mut retained = ranges
            .capacity()
            .saturating_mul(size_of::<std::ops::Range<usize>>());
        if retained > control.memory_budget_bytes() / 4 || reservation.resize(retained).is_err() {
            return Ok(None);
        }
        let mut rows = reader.scan(storage, ScanBounds::Full)?;
        while let Some(row) = rows.advance()? {
            control.check()?;
            let Some(key) = row
                .value(inner.0, &sql_types::Oid::INT8.sql_type())
                .and_then(|v| v.as_i64())
                .map_err(Error::from)?
            else {
                continue;
            };
            let values = row.into_row_values(R::layout(storage)).map_err(Error::from)?;
            retained = retained.saturating_add(row_bytes(&values));
            if entries.len() == entries.capacity() && entries.try_reserve(1).is_err() {
                return Ok(None);
            }
            let bytes = retained.saturating_add(entries.capacity().saturating_mul(size_of::<Entry>()));
            if bytes > control.memory_budget_bytes() / 4 || reservation.resize(bytes).is_err() {
                return Ok(None);
            }
            entries.push((key, entries.len(), values));
        }
        entries.sort_unstable_by_key(|(key, order, _)| (*key, *order));
        Ok(Some(Self {
            outer,
            entries,
            ranges,
            _memory: reservation,
        }))
    }

    pub(super) fn rebind(&mut self) {
        self.ranges.clear();
    }

    pub(super) fn next_batch<E: From<Error> + From<ReadInterruption>>(
        &mut self,
        output: &mut RowBatch,
        left: &[ScalarValue],
        control: ExecContext<'_>,
    ) -> Result<(), E> {
        if self.ranges.is_empty() {
            for slot in self.outer {
                let Some(key) = left
                    .get(slot.0)
                    .ok_or(Error::MissingInput)?
                    .as_i64()
                    .map_err(Error::from)?
                else {
                    continue;
                };
                let start = self.entries.partition_point(|entry| entry.0 < key);
                let end = self.entries.partition_point(|entry| entry.0 <= key);
                // Repeated outer keys must not emit a row twice.
                if start < end && !self.ranges.iter().any(|range| range.start == start) {
                    self.ranges.push(start..end);
                }
            }
        }
        while output.len() < output.required_rows().get() {
            control.check()?;
            // Merge distinct ranges by original scan order.
            let Some(index) = self
                .ranges
                .iter_mut()
                .filter(|range| range.start < range.end)
                .min_by_key(|range| self.entries[range.start].1)
                .and_then(Iterator::next)
            else {
                break;
            };
            output.push(self.entries[index].2.clone());
        }
        Ok(())
    }
}

impl<S> Prepared<'_, S> {
    /// WHERE x = ANY(...) never accepts UNKNOWN. NULL keys can be discarded.
    /// Fall back to scanning on memory pressure without retaining a partial set.
    pub(super) fn integer_keys<'a, R: StatementReader<Storage = S>>(
        &self,
        reader: &R,
        slot: scalar::InputSlot,
        control: ExecContext<'_>,
        memory: &'a MemoryBudget,
    ) -> Result<Option<IntegerKeys<'a>>, R::Error> {
        let mut rows = self.scan(reader)?;
        let mut keys = Vec::<i64>::new();
        let mut reservation = memory.reserve();
        while let Some(row) = rows.advance()? {
            control.check()?;
            let value = match row.value(slot.0,&sql_types::Oid::INT8.sql_type()).and_then(|v|v.as_i64()).map_err(scalar::Error::from)? {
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

    pub(super) fn scan<'a, R: StatementReader<Storage = S>>(
        &'a self,
        reader: &'a R,
    ) -> Result<impl Cursor<Error = R::Error> + 'a, R::Error> {
        match self {
            Self::Table(storage) => Ok(Rows::Scan(reader.scan(storage, ScanBounds::Full)?)),
            Self::Rows(layout, saved) => Ok(Rows::Saved(layout, saved.values.iter())),
        }
    }
}

enum Rows<'a, C> {
    Scan(C),
    Saved(&'a RowLayout, std::slice::Iter<'a, Vec<ScalarValue>>),
}

impl<C: Cursor> Cursor for Rows<'_, C> {
    type Error = C::Error;

    fn advance(&mut self) -> Result<Option<impl RowAccess + '_>, C::Error> {
        match self {
            Self::Scan(cursor) => Ok(cursor.advance()?.map(Item::Scan)),
            Self::Saved(layout, rows) => Ok(rows.next().map(|row| Item::Saved(layout, row))),
        }
    }
}

enum Item<'a, T> {
    Scan(T),
    Saved(&'a RowLayout, &'a [ScalarValue]),
}

impl<T: RowAccess> RowAccess for Item<'_, T> {
    fn column_count(&self) -> usize {
        match self {
            Self::Scan(row) => row.column_count(),
            Self::Saved(layout, _) => layout.len(),
        }
    }
    fn value<'a>(
        &'a self,
        slot: usize,
        declaration: &'a sql_types::SqlType,
    ) -> Result<values::ScalarValueView<'a>, values::Error> {
        match self {
            Self::Scan(row)=>row.value(slot,declaration),
            Self::Saved(_,row)=>row.get(slot).ok_or(values::Error::InvalidRow)?.view(declaration)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ReadTypes, ScanReader};
    use scalar::InputSlot;
    use sql_types::{ColumnDesc, Oid};

    struct Reader;
    struct TestCursor<'a> {
        layout: &'a RowLayout,
        keys: std::iter::Enumerate<std::array::IntoIter<i64, 4>>,
    }

    impl ReadTypes for Reader {
        type Table = ();
        type Error = error::Error;
    }

    impl ScanReader for Reader {
        type Storage = RowLayout;
        type Cursor<'a> = TestCursor<'a>;

        fn layout(storage: &Self::Storage) -> &RowLayout {
            storage
        }

        fn prepare(&self, _: &()) -> Result<RowLayout, error::Error> {
            Ok(RowLayout::new(vec![
                ColumnDesc::new(Oid::INT8.sql_type(), false);
                2
            ]))
        }

        fn scan<'a>(&'a self, layout: &'a RowLayout, _: ScanBounds) -> Result<TestCursor<'a>, error::Error> {
            Ok(TestCursor {
                layout,
                keys: [20, 10, 20, 30].into_iter().enumerate(),
            })
        }
    }

    impl Cursor for TestCursor<'_> {
        type Error = error::Error;

        fn advance(&mut self) -> Result<Option<impl RowAccess + '_>, Self::Error> {
            Ok(self.keys.next().map(|(index, key)| {
                values::Row::new(
                    self.layout,
                    vec![ScalarValue::bigint(key), ScalarValue::bigint(index as i64)],
                )
                .unwrap()
            }))
        }
    }

    #[test]
    fn lookup_rebind_merges_duplicate_keys_in_scan_order_and_releases_the_budget() {
        let layout = Reader.prepare(&()).unwrap();
        let slots = [InputSlot(0), InputSlot(1), InputSlot(2)];
        let control = ExecContext::default();
        let memory = MemoryBudget::new(4096, None);
        let mut lookup = Lookup::build(&layout, &Reader, &slots, InputSlot(0), control, &memory)
            .unwrap()
            .unwrap();
        let mut batch = RowBatch::new(NonZeroUsize::new(2).unwrap());
        for (keys, expected) in [
            ([Some(10), Some(20), Some(20)], vec![0, 1, 2]),
            ([Some(30), Some(10), None], vec![1, 3]),
            ([None, None, None], vec![]),
        ] {
            let left = keys.map(|key| key.map_or(ScalarValue::NULL, ScalarValue::bigint));
            lookup.rebind();
            let mut result = Vec::new();
            loop {
                batch.clear();
                lookup
                    .next_batch::<error::Error>(&mut batch, &left, control)
                    .unwrap();
                if batch.is_empty() {
                    break;
                }
                result.extend(batch.rows().iter().map(|row| row[1].as_i64().unwrap().unwrap()));
            }
            assert_eq!(result, expected);
        }
        assert!(memory.reserve().grow(4096).is_err());
        drop(lookup);
        memory.reserve().grow(4096).unwrap();

        let tiny = MemoryBudget::new(1, None);
        assert!(
            Lookup::build(&layout, &Reader, &slots, InputSlot(0), control, &tiny)
                .unwrap()
                .is_none()
        );
        tiny.reserve().grow(1).unwrap();
    }
}
