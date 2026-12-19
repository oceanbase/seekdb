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
use std::vec::IntoIter;

use crate::plan::{BoundSortKey, SortKey};
use scalar::Error;
use sql_types::RowLayout;
use values::NullOrder;

use crate::memory::{MemoryBudget, Reservation};
use crate::spill::{SortRow, Spill, SpillBudget};
use crate::state::{OperatorState, OuterBindings, RowBatch, State};
use crate::{ExecContext, MemoryLimit, ReadInterruption};

type Check<'a, E> = &'a dyn Fn() -> Result<(), E>;

fn compare(left: &SortRow, right: &SortRow, keys: &[BoundSortKey<'_>]) -> Result<Ordering, Error> {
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
        let left = left.get(slot, declaration)?;
        let right = right.get(slot, declaration)?;
        let nulls = if key.nulls_first {
            NullOrder::First
        } else {
            NullOrder::Last
        };
        let order = left.compare_for_ordering(right, nulls)?;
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
    fn sift<E>(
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
    for root in (0..rows.len() / 2).rev() {
        sift(rows, root, &mut greater)?;
    }
    for last in (1..rows.len()).rev() {
        rows.swap(0, last);
        sift(&mut rows[..last], 0, &mut greater)?;
    }
    Ok(())
}

pub(super) struct SortState<'a, E> {
    input: State<'a, E>,
    loaded: bool,
    keys: Vec<BoundSortKey<'a>>,
    layout: &'a RowLayout,
    signed: bool,
    control: ExecContext<'a>,
    sorted: IntoIter<SortRow>,
    memory: Reservation<'a>,
    spill_budget: Option<&'a SpillBudget>,
    spill: Option<Spill<'a>>,
}

impl<'a, E: From<Error> + From<MemoryLimit> + From<ReadInterruption>> SortState<'a, E> {
    pub(super) fn new(
        input: State<'a, E>,
        keys: &[SortKey],
        layout: &'a RowLayout,
        control: ExecContext<'a>,
        memory: &'a MemoryBudget,
    ) -> Result<Self, E> {
        Ok(Self {
            input,
            loaded: false,
            keys: SortKey::bind_all(keys, layout)?,
            layout,
            signed: layout.columns().iter().all(|column| column.sql_type.is_signed_integer()),
            control,
            sorted: Vec::new().into_iter(),
            memory: memory.reserve(),
            spill_budget: memory.spill.as_ref(),
            spill: None,
        })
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
        if self
            .memory
            .grow(added_slots.saturating_add(row.retained_bytes()))
            .is_err()
        {
            let budget = self
                .spill_budget
                .filter(|_| self.spill.is_none())
                .ok_or(MemoryLimit)?;
            if !row.can_spill(&self.keys) && !rows.iter().any(|row| row.can_spill(&self.keys)) {
                return Err(MemoryLimit.into());
            }
            let mut file = Spill::create(budget)?;
            for buffered in rows.iter_mut() {
                self.control.check()?;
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

    fn load(&mut self, batch: &mut RowBatch, outer: OuterBindings<'_>) -> Result<(), E> {
        let mut rows = Vec::new();
        loop {
            self.input.next_batch(batch, outer)?;
            if batch.is_empty() {
                break;
            }
            for row in batch.rows_mut() {
                self.control.check()?;
                if row.len() != self.layout.len() {
                    return Err(Error::InvalidRow.into());
                }
                let next = SortRow::new(std::mem::take(row), rows.len(), self.signed)?;
                self.retain(&mut rows, next)?;
            }
        }
        sort(&mut rows, &self.keys, &|| self.control.check().map_err(E::from))?;
        self.sorted = rows.into_iter();
        self.loaded = true;
        Ok(())
    }

    fn release_rows(&mut self) -> Result<(), MemoryLimit> {
        self.sorted = Vec::new().into_iter();
        self.spill = None;
        self.memory.resize(0)
    }
}

impl<E: From<Error> + From<MemoryLimit> + From<ReadInterruption>> OperatorState<E> for SortState<'_, E> {
    fn next_batch(&mut self, output: &mut RowBatch, outer: OuterBindings<'_>) -> Result<(), E> {
        if !self.loaded {
            // No output is visible before EOF, so the caller's batch can stage the input.
            self.load(output, outer)?;
        }
        self.control.check()?;
        for row in self.sorted.by_ref().take(output.required_rows().get()) {
            self.control.check()?;
            self.memory.release(row.retained_bytes());
            output.push(row.into_values(self.spill.as_mut(), self.layout)?);
        }
        if self.sorted.len() == 0 {
            self.release_rows()?;
        }
        Ok(())
    }

    fn rescan(&mut self) -> Result<(), E> {
        self.release_rows()?;
        self.loaded = false;
        self.input.rescan()
    }
}

#[test]
fn text_sort_keeps_stable_char_keys_while_spilling_other_columns() {
    use scalar::{InputSlot, SqlType, TextCollation};
    use sql_types::ColumnDesc;
    use values::ScalarValue;
    let key = SqlType::char(4, TextCollation::C);
    let payload = SqlType::varchar(200, TextCollation::C);
    let layout = RowLayout::new(vec![ColumnDesc::new(key.clone(), true), ColumnDesc::new(payload.clone(), false)]);
    let keys = [SortKey {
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

#[cfg(test)]
mod state_tests {
    use super::*;
    use crate::groups::{AggregateState, DistinctState, RowNumberState};
    use crate::plan::{AggregateCall, AggregateExpr};
    use scalar::InputSlot;
    use sql_types::{postgres::builtins::procedure, ColumnDesc, Oid};
    use std::num::NonZeroUsize;
    use values::ScalarValue;

    #[derive(Debug)]
    enum Failure {
        Limit,
        Query(Error),
        Interrupted(ReadInterruption),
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

    impl From<ReadInterruption> for Failure {
        fn from(reason: ReadInterruption) -> Self {
            Self::Interrupted(reason)
        }
    }

    struct Rows<'a> {
        rows: &'a [Vec<ScalarValue>],
        position: usize,
    }

    fn source(rows: &[Vec<ScalarValue>]) -> State<'_, Failure> {
        State::new(Rows { rows, position: 0 })
    }

    impl OperatorState<Failure> for Rows<'_> {
        fn next_batch(&mut self, output: &mut RowBatch, outer: OuterBindings<'_>) -> Result<(), Failure> {
            for row in self.rows[self.position..].iter().take(output.required_rows().get()) {
                let mut row = row.clone();
                row.extend_from_slice(outer.unwrap_or_default());
                output.push(row);
                self.position += 1;
            }
            Ok(())
        }

        fn rescan(&mut self) -> Result<(), Failure> {
            self.position = 0;
            Ok(())
        }
    }

    const KEY: SortKey = SortKey {
        slot: InputSlot(0),
        descending: false,
        nulls_first: false,
    };

    fn layout(width: usize) -> RowLayout {
        RowLayout::new(vec![ColumnDesc::new(Oid::INT8.sql_type(), true); width])
    }

    #[test]
    fn distinct_skips_duplicate_batches_and_forgets_the_previous_key_on_rescan() {
        let value = ScalarValue::bigint;
        let rows = [None, None, None, None, Some(5), Some(5), Some(8)]
            .map(|key| vec![key.map_or(ScalarValue::NULL, value)]);
        let layout = layout(1);
        let budget = MemoryBudget::new(size_of::<ScalarValue>(), None);
        let mut distinct = State::new(DistinctState::new(source(&rows), &[KEY], &layout, &budget).unwrap());
        let mut batch = RowBatch::new(NonZeroUsize::new(2).unwrap());
        distinct.next_batch(&mut batch, None).unwrap();
        assert_eq!(batch.rows(), [vec![ScalarValue::NULL]]);
        distinct.rescan().unwrap();
        for key in [ScalarValue::NULL, value(5), value(8)] {
            distinct.next_batch(&mut batch, None).unwrap();
            assert_eq!(batch.rows(), [vec![key]]);
        }
        distinct.next_batch(&mut batch, None).unwrap();
        assert!(batch.is_empty());
    }

    #[test]
    fn row_number_restarts_at_partition_boundaries_and_on_rescan() {
        let value = ScalarValue::bigint;
        let rows = [1, 1, 1, 2].map(|key| vec![value(key), ScalarValue::NULL]);
        let layout = layout(2);
        let budget = MemoryBudget::new(usize::MAX, None);
        let function = sql_function::FunctionManager::prepare_window(procedure::ROW_NUMBER).unwrap();
        let mut batch = RowBatch::new(NonZeroUsize::new(2).unwrap());
        for (partition, last) in [(&[KEY][..], 1), (&[][..], 4)] {
            let mut window = State::new(RowNumberState::new(
                source(&rows), partition, &layout, InputSlot(1), function, &budget,
            ).unwrap());
            window.next_batch(&mut batch, None).unwrap();
            window.rescan().unwrap();
            window.next_batch(&mut batch, None).unwrap();
            assert_eq!(batch.rows(), [vec![value(1), value(1)], vec![value(1), value(2)]]);
            window.next_batch(&mut batch, None).unwrap();
            assert_eq!(batch.rows(), [vec![value(1), value(3)], vec![value(2), value(last)]]);
        }
    }

    #[test]
    fn aggregate_discards_pending_rows_and_finalizes_empty_input_once_per_scan() {
        let value = ScalarValue::bigint;
        let rows = [1, 2, 3, 4, 4].map(|key| vec![value(key)]);
        let layout = layout(1);
        let budget = MemoryBudget::new(usize::MAX, None);
        let expressions = [
            AggregateExpr::GroupKey(InputSlot(0)),
            AggregateExpr::Call(AggregateCall::fixture(procedure::INT8INC, None, Some(0)).unwrap()),
        ];
        let control = ExecContext::default();
        let mut grouped = State::new(AggregateState::new(
            source(&rows), &[KEY], &layout, &expressions, control, &budget,
        ).unwrap());
        let mut batch = RowBatch::new(NonZeroUsize::new(2).unwrap());
        grouped.next_batch(&mut batch, None).unwrap();
        grouped.rescan().unwrap();
        grouped.next_batch(&mut batch, None).unwrap();
        assert_eq!(batch.rows(), [vec![value(1), value(1)], vec![value(2), value(1)]]);
        grouped.next_batch(&mut batch, None).unwrap();
        assert_eq!(batch.rows(), [vec![value(3), value(1)], vec![value(4), value(2)]]);
        grouped.next_batch(&mut batch, None).unwrap();
        assert!(batch.is_empty());

        for (keys, expected) in [(&[KEY][..], vec![]), (&[][..], vec![vec![value(0)]])] {
            let mut empty = State::new(AggregateState::new(
                source(&[]), keys, &layout, &expressions[1..], control, &budget,
            ).unwrap());
            for _ in 0..2 {
                empty.next_batch(&mut batch, None).unwrap();
                assert_eq!(batch.rows(), expected);
                empty.next_batch(&mut batch, None).unwrap();
                assert!(batch.is_empty());
                empty.rescan().unwrap();
            }
        }
    }

    #[test]
    fn sort_rebuilds_from_the_current_outer_row_after_eof() {
        let value = ScalarValue::bigint;
        let rows = [vec![value(2)], vec![value(1)]];
        let layout = layout(2);
        let budget = MemoryBudget::new(usize::MAX, None);
        let mut sort = State::new(SortState::new(
            source(&rows), &[KEY], &layout, ExecContext::default(), &budget,
        ).unwrap());
        let mut batch = RowBatch::new(NonZeroUsize::MIN);
        for binding in [7, 9] {
            let outer = [value(binding)];
            for key in [1, 2] {
                sort.next_batch(&mut batch, Some(&outer)).unwrap();
                assert_eq!(batch.rows(), [vec![value(key), value(binding)]]);
            }
            sort.next_batch(&mut batch, Some(&outer)).unwrap();
            assert!(batch.is_empty());
            sort.rescan().unwrap();
        }
    }

    #[cfg(target_pointer_width = "64")]
    fn sorted(
        input: &[Vec<ScalarValue>],
        layout: &RowLayout,
        budget: &MemoryBudget,
        control: ExecContext<'_>,
    ) -> Result<Vec<Vec<ScalarValue>>, Failure> {
        let mut sort = State::new(SortState::new(source(input), &[KEY], layout, control, budget)?);
        let mut rows = Vec::new();
        let mut batch = RowBatch::new(NonZeroUsize::new(17).unwrap());
        loop {
            sort.next_batch(&mut batch, None)?;
            if batch.is_empty() {
                return Ok(rows);
            }
            rows.extend(batch.take_rows());
        }
    }

    #[cfg(target_pointer_width = "64")]
    #[test]
    fn sort_respects_the_existing_integer_and_spill_budgets() {
        use scalar::{SqlType, TextCollation};
        use std::sync::atomic::{AtomicUsize, Ordering};

        let control = ExecContext::default();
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
        assert_eq!(sorted(&input, &layout, &budget, control).unwrap(), rows);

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
            sorted(&input, &layout, &MemoryBudget::new(limit, None), control),
            Err(Failure::Limit)
        ));
        assert!(matches!(
            sorted(
                &input,
                &layout,
                &MemoryBudget::new(limit, Some(disk - 1)),
                control
            ),
            Err(Failure::Query(Error::SpillLimit))
        ));
        let calls = AtomicUsize::new(0);
        let cancel = |_| calls.fetch_add(1, Ordering::Relaxed) == 64;
        assert!(matches!(
            sorted(&input, &layout, &budget, control.with_cancellation_probe(&cancel)),
            Err(Failure::Interrupted(ReadInterruption::Cancelled))
        ));
        // An early rescan must free both reservations before the next load.
        let mut sort = State::new(SortState::new(source(&input), &[KEY], &layout, control, &budget).unwrap());
        let mut first = RowBatch::new(NonZeroUsize::MIN);
        sort.next_batch(&mut first, None).unwrap();
        sort.rescan().unwrap();
        let mut batch = RowBatch::new(NonZeroUsize::new(rows.len()).unwrap());
        sort.next_batch(&mut batch, None).unwrap();
        assert_eq!(batch.rows(), rows);
        assert_eq!(first.rows(), &rows[..1]);
        // Cancellation and successful completion must both release the two reservations.
        for _ in 0..2 {
            let result = sorted(&input, &layout, &budget, control).unwrap();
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
    use scalar::InputSlot;
    use sql_types::{ColumnDesc, Oid};
    use values::ScalarValue;

    let keys = [
        SortKey {
            slot: InputSlot(0),
            descending: true,
            nulls_first: false,
        },
        SortKey {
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
