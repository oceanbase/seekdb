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

use std::cmp::Ordering;
use std::num::NonZeroUsize;
use std::vec::IntoIter;

use physical_plan::{BoundSortKey, SortKey};
use physical_expr::Error;
use sql_types::RowLayout;
use values::{NullOrder, ScalarValue};

use crate::operator::spill::{SignedRuns, SortRow, Spill, SpillBudget};
use crate::operator::{
    query::Pull,
    memory::{MemoryBudget, Reservation},
    MemoryLimit,
};

type Check<'a, E> = &'a dyn Fn() -> Result<(), E>;

/// Merge two ordered inputs with one lookahead row from each child.
/// The final source key in a set operation breaks ties in favor of
/// the right input, so counts are complete before we emit a left row.
pub(super) fn merge<E: From<Error> + From<MemoryLimit>>(
    left: &mut Pull<'_, E>,
    right: &mut Pull<'_, E>,
    keys: &[BoundSortKey<'_>],
    memory: &MemoryBudget,
    check: Check<'_, E>,
    run: &mut crate::operator::query::Run<'_, E>,
) -> Result<(), E> {
    let mut lookahead: [Option<Vec<ScalarValue>>; 2] = [None, None];
    let mut done = [false; 2];
    let mut reservations = [memory.reserve(), memory.reserve()];
    run(&mut |max| {
        let mut rows = Vec::new();
        while rows.len() < max.get() {
            check()?;
            for side in 0..2 {
                if lookahead[side].is_none() && !done[side] {
                    let next = if side == 0 { left(NonZeroUsize::MIN)? } else { right(NonZeroUsize::MIN)? };
                    if let Some(mut row) = next {
                        if row.len() != 1 { return Err(Error::InvalidRow.into()); }
                        reservations[side].resize(crate::operator::memory::row_bytes(&row[0]))?;
                        lookahead[side] = row.pop();
                    } else {
                        done[side] = true;
                    }
                }
            }
            let side = match &lookahead {
                [None, None] => break,
                [Some(_), None] => 0,
                [None, Some(_)] => 1,
                [Some(a), Some(b)] => {
                    let mut side = 0;
                    for &BoundSortKey { key, declaration } in keys {
                        let a = a.get(key.slot.0).ok_or(Error::InvalidRow)?.view(declaration).map_err(Error::from)?;
                        let b = b.get(key.slot.0).ok_or(Error::InvalidRow)?.view(declaration).map_err(Error::from)?;
                        let nulls = if key.nulls_first { NullOrder::First } else { NullOrder::Last };
                        let mut order = physical_expr::compare_for_ordering(a, b, nulls)?;
                        if key.descending && !a.is_null() && !b.is_null() { order = order.reverse(); }
                        if !order.is_eq() {
                            side = usize::from(order.is_gt());
                            break;
                        }
                    }
                    side
                }
            };
            rows.push(lookahead[side].take().ok_or(Error::InvalidRow)?);
            reservations[side].resize(0)?;
        }
        Ok((!rows.is_empty()).then_some(rows))
    })
}

pub(super) fn compare(left: &SortRow, right: &SortRow, keys: &[BoundSortKey<'_>]) -> Result<Ordering, Error> {
    for &BoundSortKey { key, declaration } in keys {
        let slot = key.slot.0;
        if let (Some(a), Some(b)) = (left.signed_key(slot), right.signed_key(slot)) {
            let order = a.cmp(&b);
            if order != Ordering::Equal {
                return Ok(if key.descending {
                    order.reverse()
                } else {
                    order
                });
            }
            continue;
        }
        if declaration.oid() == sql_types::Oid::RECORD_ARRAY {
            if let (Some(a), Some(b)) = (left.record_array_key(slot), right.record_array_key(slot)) {
                let order = physical_expr::record::array_order(a, b)?;
                if order.is_eq() { continue; }
                return Ok(if key.descending { order.reverse() } else { order });
            }
        }
        let left = left.get(slot, declaration)?;
        let right = right.get(slot, declaration)?;
        let nulls = if key.nulls_first {
            NullOrder::First
        } else {
            NullOrder::Last
        };
        use sql_types::query::SortComparison;
        use values::ScalarValueView::Text;
        let order = match (key.comparison, left, right) {
            (SortComparison::TextPattern, Text {bytes:a,..}, Text {bytes:b,..}) => a.cmp(b),
            (SortComparison::RecordImage, Text {bytes:a,..}, Text {bytes:b,..}) =>
                physical_expr::record::image_order(a, b, declaration.record_fields().ok_or(Error::InvalidProgram)?)?,
            _ => physical_expr::compare_for_ordering(left, right, nulls)?,
        };
        if order != Ordering::Equal {
            return Ok(
                if key.descending
                    && !left.is_null()
                    && !right.is_null()
                {
                    order.reverse()
                } else {
                    order
                },
            );
        }
    }
    Ok(Ordering::Equal)
}

pub(super) fn sift<E>(
    rows: &mut [SortRow],
    mut root: usize,
    greater: &mut impl FnMut(&SortRow, &SortRow) -> Result<bool, E>,
) -> Result<(), E> {
    // Bottom-up heapsort compares the siblings on the way down. The
    // replacement usually belongs near a leaf, so compare it with its
    // parents only on the way back up. SQL comparisons can be expensive.
    let start = root;
    while root < rows.len() / 2 {
        let mut child = root * 2 + 1;
        if child + 1 < rows.len() && greater(&rows[child + 1], &rows[child])? {
            child += 1;
        }
        rows.swap(root, child);
        root = child;
    }
    while root > start {
        let parent = (root - 1) / 2;
        if !greater(&rows[root], &rows[parent])? {
            break;
        }
        rows.swap(root, parent);
        root = parent;
    }
    Ok(())
}

pub(super) fn sort<E: From<Error>>(
    rows: &mut [SortRow],
    keys: &[BoundSortKey<'_>],
    check: Check<'_, E>,
) -> Result<(), E> {
    // A fallible heapsort keeps memory bounded and can abort between comparisons.
    let mut comparisons = 0usize;
    let mut greater = |left: &SortRow, right: &SortRow| -> Result<bool, E> {
        comparisons += 1;
        if comparisons.is_multiple_of(1024) {
            check()?;
        }
        Ok(compare(left, right, keys)?
            .then_with(|| left.ordinal.cmp(&right.ordinal))
            .is_gt())
    };
    for root in (0..rows.len() / 2).rev() {
        sift(rows, root, &mut greater)?;
    }
    for last in (1..rows.len()).rev() {
        rows.swap(0, last);
        sift(&mut rows[..last], 0, &mut greater)?;
    }
    Ok(())
}

mod peer_sort;

pub(super) struct Sort<'a, E> {
    pub(super) window_order: bool,
    pub(super) bound: Option<usize>,
    pub(super) stats: crate::operator::SortStats,
    loaded: bool,
    prefix: usize,
    pending: Option<SortRow>,
    keys: Vec<BoundSortKey<'a>>,
    layout: &'a RowLayout,
    signed: bool,
    check: Check<'a, E>,
    sorted: IntoIter<SortRow>,
    memory: Reservation,
    spill_budget: Option<&'a SpillBudget>,
    spill: Option<Spill>,
    runs: Option<SignedRuns>,
}

impl<'a, E: From<Error> + From<MemoryLimit>> Sort<'a, E> {
    pub(super) fn new(
        keys: &[SortKey],
        layout: &'a RowLayout,
        check: Check<'a, E>,
        memory: &'a MemoryBudget,
    ) -> Result<Self, Error> {
        Ok(Self {
            loaded: false,
            prefix: 0,
            window_order: false,
            bound: None,
            stats: crate::operator::SortStats { bounded: false, bytes: 0, spilled: false },
            pending: None,
            keys: SortKey::bind_all(keys, layout)?,
            layout,
            signed: layout.columns().iter().all(|column| column.sql_type.is_signed_integer()),
            check,
            sorted: Vec::new().into_iter(),
            memory: memory.reserve(),
            spill_budget: memory.spill.as_ref(),
            spill: None,
            runs: None,
        })
    }

    pub(super) fn with_prefix(mut self, prefix: usize) -> Result<Self, Error> {
        if prefix > self.keys.len() { return Err(Error::InvalidRow); }
        self.prefix = prefix;
        Ok(self)
    }

    fn flush_run(&mut self, rows: &mut Vec<SortRow>) -> Result<(), E> {
        self.stats.bytes = self.stats.bytes.max(self.memory.bytes());
        self.stats.spilled = true;
        sort(rows, &self.keys, self.check)?;
        if self.runs.is_none() {
            self.runs = Some(SignedRuns::new(self.spill_budget.ok_or(MemoryLimit)?)?);
        }
        let mut sorted = std::mem::take(rows).into_iter();
        self.runs.as_mut().ok_or(Error::InvalidProgram)?.write(
            sorted.len(), self.check, || Ok(sorted.next()),
        )?;
        drop(sorted);
        self.memory.resize(0)?;
        Ok(())
    }

    fn retain(&mut self, rows: &mut Vec<SortRow>, mut row: SortRow) -> Result<(), E> {
        let capacity = rows.capacity();
        let target = if rows.len() == capacity {
            capacity.saturating_mul(2).max(4)
        } else {
            capacity
        };
        let added_slots = (target - capacity).saturating_mul(size_of::<SortRow>());
        if let Some(spill) = &mut self.spill {
            row.spill(spill, &self.keys)?;
        }
        let additional = added_slots.saturating_add(row.retained_bytes());
        // A full stable sort can merge complete integer rows. Prefix boundaries,
        // window peer permutations and top-N heaps have separate ordering rules.
        let can_flush = self.signed && !self.layout.is_empty() && self.prefix == 0 && !self.window_order
            && self.bound.is_none() && self.spill_budget.is_some() && !rows.is_empty();
        let start_spill = self.spill.is_none() && self.memory.exceeds_sort_target(additional)
            && (can_flush || row.can_spill(&self.keys));
        if start_spill || self.memory.grow(additional).is_err() {
            if can_flush {
                self.flush_run(rows)?;
                return self.retain(rows, row);
            }
            let budget = self
                .spill_budget
                .filter(|_| self.spill.is_none())
                .ok_or(MemoryLimit)?;
            if !row.can_spill(&self.keys) && !rows.iter().any(|row| row.can_spill(&self.keys)) {
                return Err(MemoryLimit.into());
            }
            let mut file = Spill::create(budget)?;
            for buffered in rows.iter_mut() {
                (self.check)()?;
                let before = buffered.retained_bytes();
                buffered.spill(&mut file, &self.keys)?;
                let after = buffered.retained_bytes();
                if after < before {
                    self.memory.release(before - after);
                } else {
                    self.memory.grow(after - before)?;
                }
            }
            row.spill(&mut file, &self.keys)?;
            self.memory
                .grow(added_slots.saturating_add(row.retained_bytes()))?;
            self.spill = Some(file);
        }
        if target > capacity {
            rows.try_reserve_exact(target - rows.len())
                .map_err(|_| MemoryLimit)?;
            self.memory
                .grow((rows.capacity() - target).saturating_mul(size_of::<SortRow>()))?;
        }
        rows.push(row);
        Ok(())
    }

    // Keep a max heap of the best N rows. Input ordinals break ties in
    // exactly the same way as the unbounded sort across batch boundaries.
    fn retain_best(&mut self, rows: &mut Vec<SortRow>, row: SortRow, n: usize) -> Result<(), E> {
        let mut greater = |a: &SortRow,b: &SortRow| -> Result<bool,E> {
            (self.check)()?;
            Ok(compare(a,b,&self.keys)?.then_with(|| a.ordinal.cmp(&b.ordinal)).is_gt())
        };
        if !self.stats.bounded {
            if rows.len() < n || (rows.len() < n.saturating_mul(2)
                && !self.memory.exceeds_sort_target(row.retained_bytes())) {
                return self.retain(rows,row);
            }
            self.stats.bounded = true;
            for root in (0..rows.len()/2).rev() {
                sift(rows,root,&mut greater)?;
            }
            while rows.len() > n {
                let discarded = rows.swap_remove(0);
                self.memory.release(discarded.retained_bytes());
                sift(rows,0,&mut greater)?;
            }
        }
        if !greater(&rows[0], &row)? {return Ok(());}
        self.memory.release(rows[0].retained_bytes());
        rows.swap_remove(0);
        self.retain(rows,row)?;
        rows.swap(0,n-1);
        sift(rows,0,&mut |a,b| -> Result<bool,E> {
            (self.check)()?;
            Ok(compare(a,b,&self.keys)?.then_with(|| a.ordinal.cmp(&b.ordinal)).is_gt())
        })
    }

    pub(super) fn next_batch(
        &mut self,
        input: &mut Pull<'_, E>,
        max_rows: NonZeroUsize,
    ) -> Result<Option<Vec<Vec<ScalarValue>>>, E> {
        if !self.loaded {
            self.loaded = true;
            let mut rows = Vec::new();
            if let Some(first) = self.pending.take() {
                self.memory.release(first.retained_bytes());
                self.retain(&mut rows, first)?;
            }
            // Batch small window groups as in PG incremental sort. Sort
            // on all keys when a batch spans multiple prefixes: sorting
            // each prefix separately would also change peer permutations.
            // Non-window scans stay demand driven for an enclosing LIMIT.
            let minimum = if self.window_order { 32 } else { 1 };
            let demand = if self.prefix == 0 { max_rows } else { NonZeroUsize::MIN };
            let mut ordinal = rows.len();
            'group: while let Some(batch) = input(demand)? {
                if batch.len() > demand.get() { return Err(Error::InvalidRow.into()); }
                for row in batch {
                    (self.check)()?;
                    if row.len() != self.layout.len() {
                        return Err(Error::InvalidRow.into());
                    }
                    let mut next = SortRow::new(row, ordinal, self.signed)?;
                    ordinal += 1;
                    if self.prefix > 0 && rows.len() >= minimum
                        && compare(&rows[minimum - 1], &next, &self.keys[..self.prefix])? != Ordering::Equal
                    {
                        next.ordinal = 0;
                        self.memory.grow(next.retained_bytes())?;
                        self.pending = Some(next);
                        break 'group;
                    }
                    if let Some(n) = self.bound {
                        self.retain_best(&mut rows, next, n)?;
                    } else {
                        self.retain(&mut rows, next)?;
                    }
                }
            }
            self.stats.bytes = self.stats.bytes.max(self.memory.bytes());
            self.stats.spilled |= self.spill.is_some();
            if self.runs.is_some() {
                self.flush_run(&mut rows)?;
                self.runs.as_mut().ok_or(Error::InvalidProgram)?.prepare(
                    self.layout.len(), self.stats.bytes, &mut self.memory, &self.keys, self.check,
                )?;
                self.stats.bytes = self.stats.bytes.max(self.memory.bytes());
            } else if self.window_order || self.keys.iter().any(|k| k.declaration.record_fields().is_some()) {
                // Equal records may have different images. DISTINCT observes
                // which peer represents the group, just as a window can.
                peer_sort::sort(&mut rows, &self.keys, self.check)?;
            } else {
                sort(&mut rows, &self.keys[self.prefix..], self.check)?;
            }
            self.sorted = rows.into_iter();
        }
        (self.check)()?;
        if let Some(runs) = &mut self.runs {
            let mut out = Vec::new();
            while out.len() < max_rows.get() {
                (self.check)()?;
                let Some(row) = runs.next(&self.keys)? else { break };
                out.push(row.into_values(None, self.layout)?);
            }
            if runs.is_empty() {
                self.runs = None;
                self.memory.resize(0)?;
            }
            return Ok((!out.is_empty()).then_some(out));
        }
        let count = self.sorted.len().min(max_rows.get());
        if count == 0 {
            return Ok(None);
        }
        let mut out = Vec::with_capacity(count);
        for row in self.sorted.by_ref().take(count) {
            (self.check)()?;
            self.memory.release(row.retained_bytes());
            out.push(row.into_values(self.spill.as_mut(), self.layout)?);
        }
        if self.sorted.len() == 0 {
            self.sorted = Vec::new().into_iter();
            self.memory.resize(self.pending.as_ref().map_or(0, SortRow::retained_bytes))?;
            self.loaded = self.pending.is_none();
            self.spill = None;
        }
        Ok(Some(out))
    }
}

#[test]
fn text_sort_keeps_stable_char_keys_while_spilling_other_columns() {
    use charset::TextCollation;
    use physical_expr::InputSlot;
    use sql_types::SqlType;
    use sql_types::ColumnDesc;
    use values::ScalarValue;
    let key = SqlType::char(4, TextCollation::C);
    let payload = SqlType::varchar(200, TextCollation::C);
    let layout = RowLayout::new(vec![ColumnDesc::new(key.clone(), true), ColumnDesc::new(payload.clone(), false)]);
    let keys = [SortKey {
        comparison: sql_types::query::SortComparison::Default,
        slot: InputSlot(0),
        descending: false,
        nulls_first: false,
    }];
    let keys = SortKey::bind_all(&keys, &layout).unwrap();
    let budget = SpillBudget::new(4096);
    let mut file = Spill::create(&budget).unwrap();
    let mut rows = Vec::new();
    let mut originals = Vec::new();
    for (i, name) in [Some("é"), Some("a  "), None, Some("a"), Some("A")]
        .into_iter()
        .enumerate()
    {
        let label = name.map_or_else(
            || ScalarValue::NULL,
            |s| ScalarValue::from_bytes(&key, s.as_bytes()).unwrap(),
        );
        let bytes = format!("{i}{}", "中😀".repeat(32));
        let values = vec![
            label,
            ScalarValue::from_bytes(&payload, bytes.as_bytes()).unwrap(),
        ];
        let mut row = SortRow::new(values.clone(), i, false).unwrap();
        originals.push(values);
        assert!(row.can_spill(&keys));
        row.spill(&mut file, &keys).unwrap();
        rows.push(row);
    }
    sort::<Error>(&mut rows, &keys, &|| Ok(())).unwrap();
    assert_eq!(
        rows.iter().map(|row| row.ordinal).collect::<Vec<_>>(),
        [4, 1, 3, 0, 2]
    );
    for row in rows {
        let expected = &originals[row.ordinal];
        assert_eq!(&row.into_values(Some(&mut file), &layout).unwrap(), expected);
    }
}

#[cfg(all(test, target_pointer_width = "64"))]
mod budget_tests {
    use sql_types::{ColumnDesc, Oid};
    use super::*;
    use charset::TextCollation;
    use physical_expr::InputSlot;
    use sql_types::SqlType;
    use values::ScalarValue;

    #[derive(Debug)]
    enum Failure {
        Limit,
        Query(Error),
        Cancelled,
    }

    impl From<Error> for Failure {
        fn from(value: Error) -> Self {
            Self::Query(value)
        }
    }

    impl From<MemoryLimit> for Failure {
        fn from(_: MemoryLimit) -> Self {
            Self::Limit
        }
    }

    const KEY: SortKey = SortKey {
        comparison: sql_types::query::SortComparison::Default,
        slot: InputSlot(0),
        descending: false,
        nulls_first: false,
    };

    fn sorted(
        input: &[Vec<ScalarValue>],
        layout: &RowLayout,
        budget: &MemoryBudget,
        check: Check<'_, Failure>,
    ) -> Result<Vec<Vec<ScalarValue>>, Failure> {
        let mut sort = Sort::new(&[KEY], layout, check, budget)?;
        let mut source = Some(input.to_vec());
        let mut rows = Vec::new();
        let max = NonZeroUsize::new(input.len()).unwrap();
        while let Some(batch) = sort.next_batch(&mut |_| Ok(source.take()), max)? {
            rows.extend(batch);
        }
        Ok(rows)
    }

    #[test]
    fn bounded_sort_retains_stable_first_rows_across_batches() {
        let layout = RowLayout::new(vec![ColumnDesc::new(Oid::INT8.sql_type(), true); 2]);
        let rows: Vec<_> = (0..4096).map(|n| vec![
            if n % 17 == 0 { ScalarValue::NULL } else { ScalarValue::bigint((4096 - n) % 73) },
            ScalarValue::bigint(n),
        ]).collect();
        let full = sorted(&rows, &layout, &MemoryBudget::new(1 << 22, None), &|| Ok(()))
            .unwrap();
        for n in [1, 3, 33, 72] {
            let budget = MemoryBudget::new(1 << 16, None);
            let mut sort: Sort<'_, Failure> = Sort::new(&[KEY], &layout, &|| Ok(()), &budget).unwrap();
            sort.bound = Some(n);
            let mut input = rows.chunks(7);
            let mut actual = Vec::new();
            while let Some(batch) = sort.next_batch(&mut |_| Ok(input.next().map(<[_]>::to_vec)),
                NonZeroUsize::new(7).unwrap()).unwrap() {
                actual.extend(batch);
            }
            assert_eq!(actual, full[..n]);
            assert!(sort.stats.bounded && !sort.stats.spilled);
        }
    }

    #[test]
    fn signed_runs_merge_stable_nulls_and_ties_across_pulls() {
        use std::cmp::Reverse;

        let layout = RowLayout::new(vec![ColumnDesc::new(Oid::INT8.sql_type(), true); 3]);
        let keys = [
            SortKey { descending: true, nulls_first: true, ..KEY },
            SortKey { slot: InputSlot(1), ..KEY },
        ];
        let rows: Vec<_> = (0..2049).map(|n| vec![
            match n % 11 {
                0 => ScalarValue::NULL,
                1 => ScalarValue::bigint(i64::MIN),
                2 => ScalarValue::bigint(i64::MAX),
                value => ScalarValue::bigint(value - 6),
            },
            if n % 7 == 0 { ScalarValue::NULL } else { ScalarValue::bigint(n % 3) },
            ScalarValue::bigint(n),
        ]).collect();
        let mut expected = rows.clone();
        expected.sort_by_key(|row| {
            let first = row[0].as_i64().unwrap();
            let second = row[1].as_i64().unwrap();
            (first.is_some(), Reverse(first), second.is_none(), second)
        });

        // The hard limit alone forces more runs than a single merge can open.
        let budget = MemoryBudget::new(4096, Some(128 * 1024));
        let mut sort: Sort<'_, Failure> = Sort::new(&keys, &layout, &|| Ok(()), &budget).unwrap();
        let mut input = rows.chunks(17);
        let mut actual = Vec::new();
        let mut demand = NonZeroUsize::new(17).unwrap();
        while let Some(batch) = sort.next_batch(
            &mut |_| Ok(input.next().map(<[_]>::to_vec)), demand,
        ).unwrap() {
            assert!(!batch.is_empty() && batch.len() <= demand.get());
            actual.extend(batch);
            demand = NonZeroUsize::new(7).unwrap();
        }
        assert_eq!(actual, expected);
        assert!(sort.stats.spilled);
        budget.reserve().grow(4096).unwrap();
    }

    #[test]
    fn signed_sort_respects_spill_limits_and_releases_after_cancellation() {
        let layout = RowLayout::new(vec![ColumnDesc::new(Oid::INT8.sql_type(), true); 2]);
        let rows: Vec<_> = (0..257).rev().map(|n| vec![
            ScalarValue::bigint(n % 5), ScalarValue::bigint(n),
        ]).collect();
        let mut expected = rows.clone();
        expected.sort_by_key(|row| row[0].as_i64().unwrap());

        let mut tiny_disk = MemoryBudget::new(64 * 1024, Some(100));
        tiny_disk.sort_target = Some(4096);
        assert!(matches!(
            sorted(&rows, &layout, &tiny_disk, &|| Ok(())),
            Err(Failure::Query(Error::SpillLimit))
        ));
        assert!(matches!(
            sorted(&rows, &layout, &MemoryBudget::new(4096, None), &|| Ok(())),
            Err(Failure::Limit)
        ));

        // The rows fit in RAM. The per-sort target must still force a spill.
        let mut budget = MemoryBudget::new(64 * 1024, Some(10 * 1024));
        budget.sort_target = Some(4096);
        let cancelled = std::cell::Cell::new(false);
        let check = || if cancelled.get() { Err(Failure::Cancelled) } else { Ok(()) };
        let mut sort = Sort::new(&[KEY], &layout, &check, &budget).unwrap();
        let mut source = Some(rows.clone());
        let mut pull = |_| Ok(source.take());
        let demand = NonZeroUsize::new(rows.len()).unwrap();
        let first = sort.next_batch(&mut pull, demand).unwrap().unwrap();
        assert_eq!(first, expected);
        assert!(sort.stats.spilled);
        budget.reserve().grow(64 * 1024).unwrap();

        let mut sort = Sort::new(&[KEY], &layout, &check, &budget).unwrap();
        let mut input = rows.chunks(3);
        let mut pull = |_| Ok(input.next().map(<[_]>::to_vec));
        let demand = NonZeroUsize::new(3).unwrap();
        assert_eq!(sort.next_batch(&mut pull, demand).unwrap().unwrap(), expected[..3]);
        cancelled.set(true);
        assert!(matches!(sort.next_batch(&mut pull, demand), Err(Failure::Cancelled)));
        drop(sort);
        budget.reserve().grow(64 * 1024).unwrap();
        assert_eq!(sorted(&rows, &layout, &budget, &|| Ok(())).unwrap(), expected);
    }

    #[test]
    fn sort_respects_the_existing_integer_and_spill_budgets() {
        let mut rows = Vec::new();
        for n in (0..64).rev() {
            let mut row = vec![ScalarValue::bigint(n); 8];
            row[2] = ScalarValue::NULL;
            rows.push(row);
        }
        // Previous limit for 64 eight-column rows, including their sort headers.
        let input = rows.clone();
        rows.reverse();
        let budget = MemoryBudget::new(11776, None);
        let layout = RowLayout::new(vec![ColumnDesc::new(Oid::INT8.sql_type(), true); 8]);
        assert_eq!(sorted(&input, &layout, &budget, &|| Ok(())).unwrap(), rows);

        let text = SqlType::varchar(256, TextCollation::C);
        let binary = SqlType::varbinary(256);
        let mut rows = Vec::new();
        for n in 0..64 {
            let mut bytes = format!("中{n}").into_bytes();
            bytes.resize(33, b' ');
            let value = |declaration: &SqlType, data: &[u8], null: bool| {
                if null {
                    ScalarValue::NULL
                } else {
                    ScalarValue::from_bytes(declaration, data).unwrap()
                }
            };
            rows.push(vec![
                ScalarValue::bigint(n % 11),
                value(&text, &bytes, n % 5 == 1),
                value(&binary, &[0xff; 33], n % 7 == 1),
            ]);
        }
        let input = rows.clone();
        let layout = RowLayout::new(
            [Oid::INT8.sql_type(), text, binary]
                .map(|declaration| ColumnDesc::new(declaration, true))
                .into(),
        );
        rows.sort_by_key(|row| row[0].as_i64().unwrap());
        // The former threshold allowed 106 non-key values of exactly 33 bytes.
        let limit = 10048;
        let disk = 106 * 33;
        let budget = MemoryBudget::new(limit, Some(disk));
        assert!(matches!(
            sorted(&input, &layout, &MemoryBudget::new(limit, None), &|| Ok(())),
            Err(Failure::Limit)
        ));
        assert!(matches!(
            sorted(
                &input,
                &layout,
                &MemoryBudget::new(limit, Some(disk - 1)),
                &|| Ok(())
            ),
            Err(Failure::Query(Error::SpillLimit))
        ));
        let calls = std::cell::Cell::new(0);
        let cancel = || {
            calls.set(calls.get() + 1);
            if calls.get() == 65 {
                Err(Failure::Cancelled)
            } else {
                Ok(())
            }
        };
        assert!(matches!(
            sorted(&input, &layout, &budget, &cancel),
            Err(Failure::Cancelled)
        ));
        // Cancellation and successful completion must both release the two reservations.
        for _ in 0..2 {
            let result = sorted(&input, &layout, &budget, &|| Ok(())).unwrap();
            assert_eq!(result, rows);
            for (actual, expected) in result.iter().zip(&rows) {
                for ((actual, expected), column) in actual.iter().zip(expected).zip(layout.columns()) {
                    assert_eq!(actual.view(&column.sql_type), expected.view(&column.sql_type));
                }
            }
        }
    }
}

#[test]
fn signed_sort_keeps_null_order_and_stable_ties_across_batches() {
    use physical_expr::InputSlot;
    use sql_types::{ColumnDesc, Oid};
    use values::ScalarValue;

    let keys = [
        SortKey {
            comparison: sql_types::query::SortComparison::Default,
            slot: InputSlot(0),
            descending: true,
            nulls_first: false,
        },
        SortKey {
            comparison: sql_types::query::SortComparison::Default,
            slot: InputSlot(1),
            descending: false,
            nulls_first: true,
        },
    ];
    let layout = RowLayout::new(vec![ColumnDesc::new(Oid::INT8.sql_type(), true); 2]);
    let keys = SortKey::bind_all(&keys, &layout).unwrap();
    let mut rows = Vec::new();
    let mut expected = Vec::new();
    for ordinal in 0..513 {
        let a = (ordinal % 5 != 0).then_some(ordinal % 7 - 3);
        let b = (ordinal % 3 != 0).then_some(ordinal % 11);
        expected.push((std::cmp::Reverse(a), b, ordinal));
        let value = |n: Option<i64>| n.map_or(ScalarValue::NULL, ScalarValue::bigint);
        rows.push(vec![value(a), value(b)]);
    }
    expected.sort_unstable();
    let mut sorted = Vec::new();
    for batch in rows.chunks(31) {
        let first_ordinal = sorted.len();
        sorted.extend(
            batch
                .iter()
                .cloned()
                .enumerate()
                .map(|(index, row)| SortRow::new(row, first_ordinal + index, true).unwrap()),
        );
    }
    sort::<Error>(&mut sorted, &keys, &|| Ok(())).unwrap();
    for (actual, (_, _, ordinal)) in sorted.iter().zip(expected) {
        assert_eq!(actual.ordinal, ordinal as usize);
    }
}
