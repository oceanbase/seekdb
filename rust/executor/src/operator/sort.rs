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

use crate::operator::memory::{row_bytes, MemoryBudget, Reservation};
use crate::operator::query::columnar::{ChunkCursor, Columns};
use crate::operator::query::{ColumnPull, PullResult};
use crate::operator::spill::{SortRow, Spill, SpillBudget};
use crate::operator::MemoryLimit;

type Check<'a, E> = &'a dyn Fn() -> Result<(), E>;

/// Merge two ordered inputs with one lookahead row from each child.
/// The final source key in a set operation breaks ties in favor of
/// the right input, so counts are complete before we emit a left row.
pub(super) struct Merge {
    lookahead: [Option<Vec<ScalarValue>>; 2],
    done: [bool; 2],
    reservations: [Reservation; 2],
}

impl Merge {
    pub(super) fn new(memory: &MemoryBudget) -> Self {
        Self {
            lookahead: [None, None],
            done: [false; 2],
            reservations: [memory.reserve(), memory.reserve()],
        }
    }

    pub(super) fn next<E: From<Error> + From<MemoryLimit>>(
        &mut self,
        keys: &[BoundSortKey<'_>],
        max: NonZeroUsize,
        check: Check<'_, E>,
        mut pull: impl FnMut(usize, &mut DataChunk) -> Result<PullResult, E>,
        child_layouts: [&RowLayout; 2],
        output: &mut Columns<'_>,
    ) -> Result<(), E> {
        let Self {
            lookahead,
            done,
            reservations,
        } = self;
        let mut cursor = ChunkCursor::default();
        for _ in 0..max.get() {
            check()?;
            for (side, layout) in child_layouts.into_iter().enumerate() {
                if done[side] || lookahead[side].is_some() {
                    continue;
                }
                // A one-row pull leaves no unread input when we switch sides.
                let Some(row) =
                    cursor.next(&mut |_, chunk| pull(side, chunk), layout, NonZeroUsize::MIN)?
                else {
                    done[side] = true;
                    continue;
                };
                reservations[side].resize(row_bytes(&row))?;
                lookahead[side] = Some(row);
            }
            let side = match &*lookahead {
                [None, None] => break,
                [Some(_), None] => 0,
                [None, Some(_)] => 1,
                [Some(a), Some(b)] => usize::from(compare_rows(a, b, keys)?.is_gt()),
            };
            let row = lookahead[side].as_ref().ok_or(Error::InvalidRow)?;
            let more = output.append(row)?;
            lookahead[side] = None;
            reservations[side].resize(0)?;
            if !more {
                break;
            }
        }
        Ok(())
    }
}

/// All streams must use the operator family that sorted their inputs.
pub(super) fn compare_rows(
    left: &[ScalarValue],
    right: &[ScalarValue],
    keys: &[BoundSortKey<'_>],
) -> Result<Ordering, Error> {
    for bound in keys {
        let BoundSortKey { key, declaration, .. } = *bound;
        let slot = key.slot.0;
        let a = left.get(slot).ok_or(Error::InvalidRow)?;
        let b = right.get(slot).ok_or(Error::InvalidRow)?;
        if let Some(order) = bound.simple_order(a, b)? {
            if order.is_eq() { continue; }
            return Ok(if key.descending { order.reverse() } else { order });
        }
        if declaration.oid() == Oid::RECORD_ARRAY {
            if let (Some(x), Some(y)) = (a.record_array_types(), b.record_array_types()) {
                let order = physical_expr::record::array_order((a, x), (b, y))?;
                if order.is_eq() {
                    continue;
                }
                return Ok(if key.descending { order.reverse() } else { order });
            }
        }
        let order = compare_key(a.view(declaration)?, b.view(declaration)?, key, declaration)?;
        if !order.is_eq() {
            return Ok(order);
        }
    }
    Ok(Ordering::Equal)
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
        return compare_rows(a, b, keys);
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
        self.bound = bound.filter(|&n| n > 0 && self.prefix == 0 && !self.window_order);
    }

    fn flush_run<E: From<Error> + From<MemoryLimit>>(&mut self, context: &SortContext<'_, E>, rows: &mut Vec<SortRow>) -> Result<(), E> {
        self.stats.bytes = self.stats.bytes.max(self.memory.bytes());
        self.stats.spilled = true;
        sort(rows, &context.keys, context.check)?;
        if self.runs.is_none() {
            self.runs = Some(SortRuns::new(context.spill_budget.ok_or(MemoryLimit)?, context.layout.len())?);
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

    // Keep a max heap of the best N rows. Input ordinals break ties in
    // exactly the same way as the unbounded sort across batch boundaries.
    fn retain_best<E: From<Error> + From<MemoryLimit>>(&mut self, context: &SortContext<'_, E>, rows: &mut Vec<SortRow>, row: SortRow, n: usize, heap: &mut bool) -> Result<(), E> {
        let mut greater = |a: &SortRow,b: &SortRow| -> Result<bool,E> {
            (context.check)()?;
            Ok(compare(a,b,&context.keys)?.then_with(|| a.ordinal.cmp(&b.ordinal)).is_gt())
        };
        if !*heap {
            // Once N rows fit, switch to the heap before growing either
            // the vector or its payloads would force an external merge.
            let additional = Self::extra_slots(rows.len(), rows.capacity()).saturating_mul(size_of::<SortRow>())
                .saturating_add(row.retained_bytes());
            if rows.len() < n || (rows.len() < n.saturating_mul(2)
                && !self.memory.exceeds_sort_target(additional)
                && additional <= self.memory.remaining_bytes()) {
                return self.retain(context, rows, row, false);
            }
            *heap = true;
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
        self.retain(context, rows, row, true)?;
        rows.swap(0,n-1);
        sift(rows,0,&mut |a,b| -> Result<bool,E> {
            (context.check)()?;
            Ok(compare(a,b,&context.keys)?.then_with(|| a.ordinal.cmp(&b.ordinal)).is_gt())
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
        let mut heap = false;
        let mut ordinal = rows.len();
        let mut cursor = ChunkCursor::default();
        while let Some(values) = cursor.next(input, child_layout, self.input_rows)? {
            (context.check)()?;
            let mut next = SortRow::new(values, ordinal, context.signed)?;
            ordinal += 1;
            if self.prefix > 0
                && rows.len() >= minimum
                && compare(&rows[minimum - 1], &next, &context.keys[..self.prefix])?
                    != Ordering::Equal
            {
                // Prefix sorts request exactly one row, so this is
                // the only unread row when the next group begins.
                next.ordinal = 0;
                if self.runs.is_some() || self.memory.grow(next.retained_bytes()).is_err() {
                    if !self.can_merge_runs(context) { return Err(MemoryLimit.into()); }
                    self.flush_run(context, &mut rows)?;
                    self.memory.grow(next.retained_bytes())?;
                }
                self.pending = Some(next);
                return Ok(rows);
            }
            if let Some(n) = self.bound.filter(|_| self.runs.is_none()) {
                self.retain_best(context, &mut rows, next, n, &mut heap)?;
            } else {
                self.retain(context, &mut rows, next, false)?;
            }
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
                if !rows.is_empty() { self.flush_run(context, &mut rows)?; }
                let available = self.stats.bytes.saturating_sub(self.memory.bytes());
                self.runs.as_mut().ok_or(Error::InvalidProgram)?.prepare(
                    available, &mut self.memory, &context.keys, context.check,
                )?;
                self.stats.bytes = self.stats.bytes.max(self.memory.bytes());
            } else if self.window_order || context.keys.iter().any(|k| k.declaration.record_fields().is_some()) {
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
                if !output.is_empty() && runs.head_bytes() > self.memory.remaining_bytes() { break; }
                let Some(row) = runs.next(&context.keys)? else { break };
                let released = runs.consumed(row.retained_bytes());
                let values = row.into_values(None, context.layout)?;
                if !output.transfer(&values, &mut self.memory, released)? { break; }
            }
            if runs.is_empty() {
                self.runs = None;
                self.memory.resize(self.pending.as_ref().map_or(0, SortRow::retained_bytes))?;
                self.loaded = self.pending.is_none();
            }
            return Ok(());
        }
        let count = self.sorted.len().min(max_rows.get());
        output.limit_group(count);
        for _ in 0..count {
            (context.check)()?;
            if !output.is_empty() && self.sorted.as_slice()[0].restored_bytes() > self.memory.remaining_bytes() {
                break;
            }
            let row = self.sorted.next().ok_or(Error::InvalidRow)?;
            // Keep the source charged until the writer has copied it,
            // including payloads restored from the spill file.
            let retained = row.retained_bytes();
            let values = row.into_values(self.spill.as_mut(), context.layout)?;
            let restored = row_bytes(&values).saturating_sub(retained);
            self.memory.grow(restored)?;
            let more = output.transfer(&values, &mut self.memory, retained + restored)?;
            if !more {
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
}
