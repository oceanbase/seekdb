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

use column_batch::DataChunk;
use physical_expr::Error;
use physical_plan::{BoundSortKey, SortKey};
use sql_types::{Oid, RowLayout};
use values::{NullOrder, ScalarValue};

use crate::operator::memory::{MemoryBudget, Reservation};
use crate::operator::query::columnar::Columns;
use crate::operator::query::{ColumnPull, PullResult};
use crate::operator::spill::{SortRow, Spill, SpillBudget};
use crate::operator::MemoryLimit;

type Check<'a, E> = &'a dyn Fn() -> Result<(), E>;

mod merge;
pub(super) use merge::{Merge, MergeInput, SortEntry};

/// All streams must use the operator family that sorted their inputs.
fn compare_values(
    a: &ScalarValue,
    b: &ScalarValue,
    bound: &BoundSortKey<'_>,
) -> Result<Ordering, Error> {
    let BoundSortKey {
        key, declaration, ..
    } = *bound;
    if let Some(order) = bound.simple_order(a, b)? {
        return Ok(if key.descending {
            order.reverse()
        } else {
            order
        });
    }
    if declaration.oid() == Oid::RECORD_ARRAY {
        if let (Some(x), Some(y)) = (a.record_array_types(), b.record_array_types()) {
            let order = physical_expr::record::array_order((a, x), (b, y))?;
            return Ok(if key.descending {
                order.reverse()
            } else {
                order
            });
        }
    }
    compare_key(a.view(declaration)?, b.view(declaration)?, key, declaration)
}

fn compare_key(
    left: values::ScalarValueView<'_>,
    right: values::ScalarValueView<'_>,
    key: SortKey,
    declaration: &sql_types::SqlType,
) -> Result<Ordering, Error> {
    use sql_types::query::SortComparison;
    use values::ScalarValueView::Text;
    let nulls = if key.nulls_first { NullOrder::First } else { NullOrder::Last };
    let order = match (key.comparison, left, right) {
        (SortComparison::TextPattern, Text { bytes: a, .. }, Text { bytes: b, .. }) => a.cmp(b),
        (SortComparison::RecordImage, Text { bytes: a, .. }, Text { bytes: b, .. }) => {
            let fields = declaration.record_fields().ok_or(Error::InvalidProgram)?;
            physical_expr::record::image_order(a, b, fields)?
        }
        _ => physical_expr::compare_for_ordering(left, right, nulls)?,
    };
    Ok(if key.descending && !left.is_null() && !right.is_null() {
        order.reverse()
    } else {
        order
    })
}

pub(super) fn compare(left: &SortRow, right: &SortRow, keys: &[BoundSortKey<'_>]) -> Result<Ordering, Error> {
    if let (Some(a), Some(b)) = (left.key_columns(), right.key_columns()) {
        for bound in keys {
            let slot = bound.key.slot.0;
            let order = compare_values(
                a.get(slot).ok_or(Error::InvalidRow)?,
                b.get(slot).ok_or(Error::InvalidRow)?,
                bound,
            )?;
            if !order.is_eq() {
                return Ok(order);
            }
        }
        return Ok(Ordering::Equal);
    }
    for &BoundSortKey { key, declaration, .. } in keys {
        let slot = key.slot.0;
        let order = match (left.signed_key(slot), right.signed_key(slot)) {
            (Some(a), Some(b)) if key.descending => b.cmp(&a),
            (Some(a), Some(b)) => a.cmp(&b),
            _ => compare_key(left.get(slot, declaration)?, right.get(slot, declaration)?, key, declaration)?,
        };
        if !order.is_eq() {
            return Ok(order);
        }
    }
    Ok(Ordering::Equal)
}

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
mod runs;
use runs::SortRuns;

/// A sort may be paused between any two output rows. Keep the merge
/// position and spill file with the operator, never with a reader borrow.
pub(super) struct Sort {
    pub(super) stats: crate::operator::SortStats,
    window_order: bool,
    bound: Option<usize>,
    input_rows: NonZeroUsize,
    loaded: bool,
    prefix: usize,
    pending: Option<SortRow>,
    sorted: IntoIter<SortRow>,
    memory: Reservation,
    spill: Option<Spill>,
    runs: Option<SortRuns>,
}

pub(super) struct SortContext<'a, E> {
    keys: Vec<BoundSortKey<'a>>,
    layout: &'a RowLayout,
    signed: bool,
    run_layout: bool,
    check: Check<'a, E>,
    spill_budget: Option<&'a SpillBudget>,
}

impl<'a, E> SortContext<'a, E> {
    pub(super) fn bind(
        keys: &[SortKey],
        layout: &'a RowLayout,
        check: Check<'a, E>,
        memory: &'a MemoryBudget,
    ) -> Result<Self, Error> {
        let keys = SortKey::bind_all(keys, layout)?;
        let signed = layout.columns().iter().all(|column| column.sql_type.is_signed_integer());
        // Keep payload-only spilling for wide non-key columns. Text keys
        // must stay available to comparisons throughout the merge.
        let is_text = |declaration: &sql_types::SqlType| matches!(declaration.builtin(), Some(Oid::TEXT | Oid::VARCHAR));
        let run_layout = signed || (keys.iter().any(|key| is_text(key.declaration))
            && layout.columns().iter().all(|column| {
                column.sql_type.is_signed_integer() || is_text(&column.sql_type)
            }));
        Ok(Self {
            keys,
            layout,
            signed,
            run_layout,
            check,
            spill_budget: memory.spill.as_ref(),
        })
    }
}

impl Sort {
    pub(super) fn new(
        memory: &MemoryBudget,
        prefix: usize,
        window_order: bool,
        bound: Option<usize>,
        ordered_input: bool,
    ) -> Self {
        // A blocking sort consumes all input even for FETCH 1. Prefix
        // sorts and ordered pipelines keep the exact stopping boundary.
        let input_rows = if prefix > 0 || ordered_input {
            NonZeroUsize::MIN
        } else {
            NonZeroUsize::new(column_batch::MAX_ROWS).unwrap()
        };
        let mut sort = Self {
            loaded: false,
            prefix,
            window_order,
            input_rows,
            bound: None,
            stats: crate::operator::SortStats { bounded: false, bytes: 0, spilled: false },
            pending: None,
            sorted: Vec::new().into_iter(),
            memory: memory.reserve(),
            spill: None,
            runs: None,
        };
        sort.set_bound(bound);
        sort
    }

    pub(super) fn set_bound(&mut self, bound: Option<usize>) {
        debug_assert!(!self.loaded);
        self.bound = bound.filter(|&n| n > 0 && !self.window_order);
    }

    fn flush_run<E: From<Error> + From<MemoryLimit>>(&mut self, context: &SortContext<'_, E>, rows: &mut Vec<SortRow>) -> Result<(), E> {
        self.stats.bytes = self.stats.bytes.max(self.memory.bytes());
        self.stats.spilled = true;
        sort(rows, &context.keys, context.check)?;
        if self.runs.is_none() {
            self.runs = Some(SortRuns::new(context.spill_budget.ok_or(MemoryLimit)?)?);
        }
        self.runs.as_mut().ok_or(Error::InvalidProgram)?.write(std::mem::take(rows), context.check)?;
        self.memory.resize(0)?;
        Ok(())
    }

    fn can_merge_runs<E>(&self, context: &SortContext<'_, E>) -> bool {
        context.run_layout && !context.layout.is_empty() && !self.window_order
            && context.spill_budget.is_some() && self.spill.is_none()
    }

    fn extra_slots(len: usize, capacity: usize) -> usize {
        if len == capacity {
            capacity.max(4)
        } else {
            0
        }
    }

    fn retain<E: From<Error> + From<MemoryLimit>>(&mut self, context: &SortContext<'_, E>, rows: &mut Vec<SortRow>, mut row: SortRow, heap: bool) -> Result<(), E> {
        let capacity = rows.capacity();
        let extra = Self::extra_slots(rows.len(), rows.capacity());
        let target = capacity.saturating_add(extra);
        let added_slots = extra.saturating_mul(size_of::<SortRow>());
        if let Some(spill) = &mut self.spill {
            row.spill(spill, &context.keys)?;
        }
        let additional = added_slots.saturating_add(row.retained_bytes());
        // Runs never cross a prefix boundary. Window peer permutations
        // and top-N heaps have separate ordering rules.
        let can_merge = !heap && self.can_merge_runs(context);
        let can_flush = can_merge && !rows.is_empty();
        let start_spill = self.spill.is_none() && self.memory.exceeds_sort_target(additional)
            && if can_merge { can_flush } else { row.can_spill(&context.keys) };
        if start_spill || self.memory.grow(additional).is_err() {
            if can_flush {
                self.flush_run(context, rows)?;
                return self.retain(context, rows, row, false);
            }
            let budget = context
                .spill_budget
                .filter(|_| self.spill.is_none() && self.runs.is_none())
                .ok_or(MemoryLimit)?;
            if !row.can_spill(&context.keys) && !rows.iter().any(|row| row.can_spill(&context.keys)) {
                return Err(MemoryLimit.into());
            }
            let mut file = Spill::create(budget)?;
            for buffered in rows.iter_mut() {
                (context.check)()?;
                let before = buffered.retained_bytes();
                buffered.spill(&mut file, &context.keys)?;
                let after = buffered.retained_bytes();
                if after < before {
                    self.memory.release(before - after);
                } else {
                    self.memory.grow(after - before)?;
                }
            }
            row.spill(&mut file, &context.keys)?;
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

    fn discard_worst(&mut self, rows: &mut Vec<SortRow>) {
        let discarded = rows.swap_remove(0);
        self.memory.release(discarded.retained_bytes());
    }

    fn start_top_n<E: From<Error>>(
        &mut self,
        context: &SortContext<'_, E>,
        rows: &mut Vec<SortRow>,
        bound: usize,
    ) -> Result<(), E> {
        for root in (0..rows.len() / 2).rev() {
            Self::sift_best(context, rows, root)?;
        }
        while rows.len() > bound {
            self.discard_worst(rows);
            Self::sift_best(context, rows, 0)?;
        }
        self.stats.bounded = true;
        Ok(())
    }

    fn retain_candidate<E: From<Error> + From<MemoryLimit>>(
        &mut self,
        context: &SortContext<'_, E>,
        rows: &mut Vec<SortRow>,
        row: SortRow,
        heap: &mut bool,
    ) -> Result<(), E> {
        // Between N and 2N candidates, only memory pressure warrants a heap.
        // Use the exact retained charge after releasing an exhausted batch.
        if let Some(bound) = self
            .bound
            .filter(|&bound| !*heap && self.runs.is_none() && rows.len() >= bound)
        {
            let additional = Self::extra_slots(rows.len(), rows.capacity())
                .saturating_mul(size_of::<SortRow>())
                .saturating_add(row.retained_bytes());
            if self.memory.exceeds_sort_target(additional)
                || additional > self.memory.remaining_bytes()
            {
                self.start_top_n(context, rows, bound)?;
                *heap = true;
                if !compare(&row, &rows[0], &context.keys)?.is_lt() {
                    return Ok(());
                }
                self.discard_worst(rows);
            }
        }
        self.retain(context, rows, row, *heap)?;
        if *heap {
            let last = rows.len() - 1;
            rows.swap(0, last);
            Self::sift_best(context, rows, 0)?;
        }
        Ok(())
    }

    fn sift_best<E: From<Error>>(
        context: &SortContext<'_, E>,
        rows: &mut [SortRow],
        root: usize,
    ) -> Result<(), E> {
        sift(rows, root, &mut |a, b| {
            (context.check)()?;
            Ok(compare(a, b, &context.keys)?
                .then_with(|| a.ordinal.cmp(&b.ordinal))
                .is_gt())
        })
    }

    fn load_group<E: From<Error> + From<MemoryLimit>>(
        &mut self,
        context: &SortContext<'_, E>,
        input: &mut ColumnPull<'_, E>,
        child_layout: &RowLayout,
    ) -> Result<Vec<SortRow>, E> {
        if self.prefix > context.keys.len() || child_layout.len() != context.layout.len() {
            return Err(Error::InvalidRow.into());
        }
        let mut rows = Vec::new();
        if let Some(first) = self.pending.take() {
            self.memory.release(first.retained_bytes());
            self.retain(context, &mut rows, first, false)?;
        }
        // Batch small window groups as in PG incremental sort. Sort
        // on all keys when a batch spans multiple prefixes because
        // sorting each prefix separately would change peer permutations.
        // Non-window scans stay demand driven for an enclosing LIMIT.
        let minimum = if self.window_order { 32 } else { 1 };
        // Statistics span the operator. Each prefix group owns a fresh heap.
        let mut heap = false;
        let mut ordinal = rows.len();
        let mut batch = DataChunk::default();
        while input(self.input_rows, &mut batch)? == PullResult::Data {
            let count = batch.logical_len();
            if !(1..=self.input_rows.get()).contains(&count) {
                return Err(Error::InvalidRow.into());
            }
            let mut materializer = None;
            let mut last = None;
            let mut next_group = false;
            for (index, position) in batch.rows().iter(batch.physical_len()).enumerate() {
                (context.check)()?;
                let current = ordinal;
                ordinal += 1;
                let candidate = SortEntry::Input(&batch, child_layout, position);
                // The lookahead belongs to the next group. It must neither
                // trigger the 2N threshold nor be discarded as a losing key.
                next_group = self.prefix > 0
                    && rows.len() >= minimum
                    && !SortEntry::Stored(&rows[minimum - 1])
                        .compare(candidate, &context.keys[..self.prefix])?
                        .is_eq();
                if let Some(bound) = self.bound.filter(|&bound| {
                    !next_group && !heap && self.runs.is_none() && rows.len() >= bound.saturating_mul(2)
                }) {
                    self.start_top_n(context, &mut rows, bound)?;
                    heap = true;
                }
                if heap && !next_group {
                    let worst = SortEntry::Stored(&rows[0]);
                    if !candidate.compare(worst, &context.keys)?.is_lt() {
                        continue;
                    }
                    self.discard_worst(&mut rows);
                }
                let row = if context.signed {
                    SortRow::read_signed(&batch, child_layout, position, current)?
                } else {
                    // Prepare repeated projection aliases once, only if this
                    // batch contributes a payload to the sort.
                    if materializer.is_none() {
                        materializer = Some(batch.materializer(child_layout).map_err(Error::from)?);
                    }
                    let reader = materializer.as_ref().ok_or(Error::InvalidProgram)?;
                    SortRow::new(reader.retain(position).map_err(Error::from)?, current)
                };
                if index + 1 == count {
                    last = Some(row);
                } else {
                    self.retain_candidate(context, &mut rows, row, &mut heap)?;
                }
            }
            // Release the source before charging its last retained row.
            // Prefix sorts pull exactly one row and always take this path.
            drop(materializer);
            batch.clear();
            let Some(mut next) = last else { continue };
            if next_group {
                // Prefix sorts request exactly one row, so this is
                // the only unread row when the next group begins.
                next.ordinal = 0;
                if self.runs.is_some() || self.memory.grow(next.retained_bytes()).is_err() {
                    if !self.can_merge_runs(context) {
                        return Err(MemoryLimit.into());
                    }
                    self.flush_run(context, &mut rows)?;
                    self.memory.grow(next.retained_bytes())?;
                }
                self.pending = Some(next);
                return Ok(rows);
            }
            self.retain_candidate(context, &mut rows, next, &mut heap)?;
        }
        Ok(rows)
    }

    pub(super) fn next<E: From<Error> + From<MemoryLimit>>(
        &mut self,
        context: &SortContext<'_, E>,
        input: &mut ColumnPull<'_, E>,
        child_layout: &RowLayout,
        max_rows: NonZeroUsize,
        output: &mut Columns<'_>,
    ) -> Result<(), E> {
        if !self.loaded {
            let mut rows = self.load_group(context, input, child_layout)?;
            self.stats.bytes = self.stats.bytes.max(self.memory.bytes());
            self.stats.spilled |= self.spill.is_some();
            if self.runs.is_some() {
                if !rows.is_empty() {
                    self.flush_run(context, &mut rows)?;
                }
                let available = self.stats.bytes.saturating_sub(self.memory.bytes());
                self.runs.as_mut().ok_or(Error::InvalidProgram)?.prepare(
                    available,
                    &mut self.memory,
                    context,
                )?;
                self.stats.bytes = self.stats.bytes.max(self.memory.bytes());
            } else if self.window_order
                || context
                    .keys
                    .iter()
                    .any(|k| k.declaration.record_fields().is_some())
            {
                // Equal records may have different images. DISTINCT observes
                // which peer represents the group, just as a window can.
                peer_sort::sort(&mut rows, &context.keys, context.check)?;
            } else {
                sort(&mut rows, &context.keys[self.prefix..], context.check)?;
            }
            self.sorted = rows.into_iter();
            self.loaded = true;
        }
        (context.check)()?;
        if let Some(runs) = &mut self.runs {
            while output.len() < max_rows.get() {
                (context.check)()?;
                if !output.is_empty() && runs.head_bytes() > self.memory.remaining_bytes() {
                    break;
                }
                let Some(row) = runs.next(&context.keys, context.layout)? else {
                    break;
                };
                let released = runs.consumed(row.retained_bytes());
                if !Self::write(&row, output, &mut self.memory, released)? {
                    break;
                }
            }
            if runs.is_empty() {
                self.runs = None;
                self.memory
                    .resize(self.pending.as_ref().map_or(0, SortRow::retained_bytes))?;
                self.loaded = self.pending.is_none();
            }
            return Ok(());
        }
        let count = self.sorted.len().min(max_rows.get());
        output.limit_group(count);
        for _ in 0..count {
            (context.check)()?;
            if !output.is_empty()
                && self.sorted.as_slice()[0].restored_bytes() > self.memory.remaining_bytes()
            {
                break;
            }
            let mut row = self.sorted.next().ok_or(Error::InvalidRow)?;
            // Reserve before reading a payload. Its descriptor remains
            // charged until the completed row has been handed to the writer.
            let released = row.restored_bytes();
            self.memory.grow(released - row.retained_bytes())?;
            row.restore_payloads(self.spill.as_mut(), context.layout)?;
            if !Self::write(&row, output, &mut self.memory, released)? {
                break;
            }
        }
        if self.sorted.len() == 0 {
            self.sorted = Vec::new().into_iter();
            self.memory
                .resize(self.pending.as_ref().map_or(0, SortRow::retained_bytes))?;
            self.loaded = self.pending.is_none();
            self.spill = None;
        }
        Ok(())
    }

    fn write(
        row: &SortRow,
        output: &mut Columns<'_>,
        memory: &mut Reservation,
        released: usize,
    ) -> Result<bool, Error> {
        if let Some(values) = row.signed_values() {
            let more = output.append_fields(values.len(), |slot, writer| {
                let value = values[slot].map_or(ScalarValue::NULL, ScalarValue::bigint);
                Ok(writer.append(&value)?)
            })?;
            memory.release(released);
            Ok(more)
        } else {
            output.transfer(row.values()?, memory, released)
        }
    }
}
