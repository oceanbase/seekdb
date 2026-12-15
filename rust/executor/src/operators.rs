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

use crate::plan::SortKey;
use values::{NullOrder, ScalarValue, ScalarValueView};
use scalar::Error;

use crate::{BatchSource, MemoryLimit, memory::{MemoryBudget, Reservation}};
use crate::spill::{SortRow, Spill, SpillBudget};

type SortValues = Vec<ScalarValue>;
type Check<'a, E> = &'a dyn Fn() -> Result<(), E>;

fn compare(left: &SortValues, right: &SortValues, keys: &[SortKey]) -> Result<Ordering, Error> {
    for key in keys {
        let left = left.get(key.slot.0).ok_or(Error::InvalidRow)?.view();
        let right = right.get(key.slot.0).ok_or(Error::InvalidRow)?.view();
        let nulls = if key.nulls_first {
            NullOrder::First
        } else {
            NullOrder::Last
        };
        let order = left.compare_for_ordering(right, nulls)?;
        if order != Ordering::Equal {
            return Ok(
                if key.descending
                    && !matches!(left, ScalarValueView::Null(_))
                    && !matches!(right, ScalarValueView::Null(_))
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

fn sort<E: From<Error>>(rows: &mut [SortRow], keys: &[SortKey], check: Check<'_, E>) -> Result<(), E> {
    // A fallible heapsort keeps memory bounded and can abort between comparisons.
    let mut comparisons = 0usize;
    let mut greater = |left: &SortRow, right: &SortRow| -> Result<bool, E> {
        comparisons += 1;
        if comparisons.is_multiple_of(1024) {
            check()?;
        }
        Ok(compare(&left.values, &right.values, keys)?
            .then_with(|| left.ordinal.cmp(&right.ordinal))
            .is_gt())
    };
    fn sift<E>(
        rows: &mut [SortRow],
        mut root: usize,
        greater: &mut impl FnMut(&SortRow, &SortRow) -> Result<bool, E>,
    ) -> Result<(), E> {
        while root < rows.len() / 2 {
            let mut child = root * 2 + 1;
            if child + 1 < rows.len() && greater(&rows[child + 1], &rows[child])? {
                child += 1;
            }
            if !greater(&rows[child], &rows[root])? {
                break;
            }
            rows.swap(root, child);
            root = child;
        }
        Ok(())
    }
    for root in (0..rows.len() / 2).rev() {
        sift(rows, root, &mut greater)?;
    }
    for last in (1..rows.len()).rev() {
        rows.swap(0, last);
        sift(&mut rows[..last], 0, &mut greater)?;
    }
    Ok(())
}

pub(super) struct Sort<'a, S: BatchSource> {
    input: Option<S>,
    keys: &'a [SortKey],
    check: Check<'a, S::Error>,
    sorted: IntoIter<SortRow>,
    memory: Reservation<'a>,
    spill_budget: Option<&'a SpillBudget>,
    spill: Option<Spill<'a>>,
}

impl<'a, S: BatchSource> Sort<'a, S> {
    pub(super) fn new(
        input: S, keys: &'a [SortKey], check: Check<'a, S::Error>,
        memory: &'a MemoryBudget,
    ) -> Self {
        Self {
            input: Some(input), keys, check, sorted: Vec::new().into_iter(),
            memory: memory.reserve(), spill_budget: memory.spill.as_ref(), spill: None,
        }
    }
}

impl<S: BatchSource<Row = SortValues>> Sort<'_, S>
where
    S::Error: From<Error> + From<MemoryLimit>,
{
    fn retain(&mut self, rows: &mut Vec<SortRow>, mut row: SortRow) -> Result<(), S::Error> {
        let capacity = rows.capacity();
        let target = if rows.len() == capacity { capacity.saturating_mul(2).max(4) } else { capacity };
        let added_slots = (target - capacity).saturating_mul(size_of::<SortRow>());
        if let Some(spill) = &mut self.spill {
            row.spill(spill, self.keys)?;
        }
        if self.memory.grow(added_slots.saturating_add(row.retained_bytes())).is_err() {
            let budget = self.spill_budget.filter(|_| self.spill.is_none()).ok_or(MemoryLimit)?;
            if !row.can_spill(self.keys) && !rows.iter().any(|row| row.can_spill(self.keys)) {
                return Err(MemoryLimit.into());
            }
            let mut file = Spill::create(budget)?;
            for buffered in rows.iter_mut() {
                (self.check)()?;
                let before = buffered.retained_bytes();
                buffered.spill(&mut file, self.keys)?;
                let after = buffered.retained_bytes();
                if after < before {
                    self.memory.release(before - after);
                } else {
                    self.memory.grow(after - before)?;
                }
            }
            row.spill(&mut file, self.keys)?;
            self.memory.grow(added_slots.saturating_add(row.retained_bytes()))?;
            self.spill = Some(file);
        }
        if target > capacity {
            rows.try_reserve_exact(target - rows.len()).map_err(|_| MemoryLimit)?;
            self.memory.grow((rows.capacity() - target).saturating_mul(size_of::<SortRow>()))?;
        }
        rows.push(row);
        Ok(())
    }
}

impl<S: BatchSource<Row = SortValues>> BatchSource for Sort<'_, S>
where
    S::Error: From<Error> + From<MemoryLimit>,
{
    type Row = SortValues;
    type Error = S::Error;

    fn next_batch(&mut self, max_rows: NonZeroUsize) -> Result<Option<Vec<SortValues>>, S::Error> {
        if let Some(mut input) = self.input.take() {
            let mut rows = Vec::new();
            while let Some(batch) = input.next_batch(max_rows)? {
                for row in batch {
                    (self.check)()?;
                    let ordinal = rows.len();
                    self.retain(&mut rows, SortRow::new(row, ordinal))?;
                }
            }
            sort(&mut rows, self.keys, self.check)?;
            self.sorted = rows.into_iter();
        }
        (self.check)()?;
        let mut batch = Vec::new();
        for row in self.sorted.by_ref().take(max_rows.get()) {
            (self.check)()?;
            self.memory.release(row.retained_bytes());
            batch.push(row.restore(self.spill.as_mut())?);
        }
        if self.sorted.len() == 0 {
            self.sorted = Vec::new().into_iter();
            self.memory.resize(0)?;
            self.spill = None;
        }
        Ok((!batch.is_empty()).then_some(batch))
    }
}

#[test]
fn text_sort_keeps_stable_char_keys_while_spilling_other_columns() {
    use scalar::{InputSlot, LogicalType, TextCollation};
    let key = LogicalType::char(4, TextCollation::C);
    let payload = LogicalType::varchar(200, TextCollation::C);
    let keys = [SortKey { slot: InputSlot(0), descending: false, nulls_first: false }];
    let budget = SpillBudget::new(4096);
    let mut file = Spill::create(&budget).unwrap();
    let mut rows = Vec::new();
    let mut originals = Vec::new();
    for (i, name) in [Some("é"), Some("a  "), None, Some("a"), Some("A")].into_iter().enumerate() {
        let label = name.map_or_else(|| ScalarValue::null(key.clone()),
            |s| ScalarValue::from_bytes(&key, s.as_bytes()).unwrap());
        let bytes = format!("{i}{}", "中😀".repeat(32));
        let values = vec![label, ScalarValue::from_bytes(&payload, bytes.as_bytes()).unwrap()];
        let mut row = SortRow::new(values.clone(), i);
        originals.push(values);
        assert!(row.can_spill(&keys));
        row.spill(&mut file, &keys).unwrap();
        rows.push(row);
    }
    sort::<Error>(&mut rows, &keys, &|| Ok(())).unwrap();
    assert_eq!(rows.iter().map(|row| row.ordinal).collect::<Vec<_>>(), [4, 1, 3, 0, 2]);
    for row in rows {
        let expected = &originals[row.ordinal];
        assert_eq!(&row.restore(Some(&mut file)).unwrap(), expected);
    }
}
