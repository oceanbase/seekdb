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
use sql_types::{Oid, RowLayout};
use values::{NullOrder, ScalarValue};

use crate::operator::spill::{SortRow, SortRuns, Spill, SpillBudget};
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
                [Some(a), Some(b)] => usize::from(compare_rows(a, b, keys)?.is_gt()),
            };
            rows.push(lookahead[side].take().ok_or(Error::InvalidRow)?);
            reservations[side].resize(0)?;
        }
        Ok((!rows.is_empty()).then_some(rows))
    })
}

/// All streams must use the operator family that sorted their inputs.
pub(super) fn compare_rows(
    left: &[ScalarValue],
    right: &[ScalarValue],
    keys: &[BoundSortKey<'_>],
) -> Result<Ordering, Error> {
    for &BoundSortKey { key, declaration } in keys {
        let slot = key.slot.0;
        let a = left.get(slot).ok_or(Error::InvalidRow)?;
        let b = right.get(slot).ok_or(Error::InvalidRow)?;
        // The bound layout gives both slots the same type. During heap and
        // merge comparisons, avoid rebuilding two views for each simple key.
        // Keep NULL placement and specialized operator families below.
        if key.comparison == sql_types::query::SortComparison::Default && !a.is_null() && !b.is_null() {
            let order = match declaration.builtin() {
                Some(Oid::INT2 | Oid::INT4 | Oid::INT8) => Some(a.as_i64()?.cmp(&b.as_i64()?)),
                Some(Oid::TEXT | Oid::VARCHAR) => {
                    let rule = declaration.text_collation().ok_or(Error::InvalidProgram)?;
                    Some(rule.compare(
                        a.as_bytes()?.ok_or(Error::InvalidRow)?,
                        b.as_bytes()?.ok_or(Error::InvalidRow)?,
                    ))
                }
                _ => None,
            };
            if let Some(order) = order {
                if order.is_eq() { continue; }
                return Ok(if key.descending { order.reverse() } else { order });
            }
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
    for &BoundSortKey { key, declaration } in keys {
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
    run_layout: bool,
    check: Check<'a, E>,
    sorted: IntoIter<SortRow>,
    memory: Reservation,
    spill_budget: Option<&'a SpillBudget>,
    spill: Option<Spill>,
    runs: Option<SortRuns>,
}

impl<'a, E: From<Error> + From<MemoryLimit>> Sort<'a, E> {
    pub(super) fn new(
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
            loaded: false,
            prefix: 0,
            window_order: false,
            bound: None,
            stats: crate::operator::SortStats { bounded: false, bytes: 0, spilled: false },
            pending: None,
            keys,
            layout,
            signed,
            run_layout,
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
            self.runs = Some(SortRuns::new(self.spill_budget.ok_or(MemoryLimit)?)?);
        }
        self.runs.as_mut().ok_or(Error::InvalidProgram)?.write(std::mem::take(rows), self.check)?;
        self.memory.resize(0)?;
        Ok(())
    }

    fn can_merge_runs(&self) -> bool {
        self.run_layout && !self.layout.is_empty() && !self.window_order
            && self.spill_budget.is_some() && self.spill.is_none()
    }

    fn extra_slots(len: usize, capacity: usize) -> usize {
        if len == capacity {
            capacity.max(4)
        } else {
            0
        }
    }

    fn retain(&mut self, rows: &mut Vec<SortRow>, mut row: SortRow, heap: bool) -> Result<(), E> {
        let capacity = rows.capacity();
        let extra = Self::extra_slots(rows.len(), rows.capacity());
        let target = capacity.saturating_add(extra);
        let added_slots = extra.saturating_mul(size_of::<SortRow>());
        if let Some(spill) = &mut self.spill {
            row.spill(spill, &self.keys)?;
        }
        let additional = added_slots.saturating_add(row.retained_bytes());
        // Runs never cross a prefix boundary. Window peer permutations
        // and top-N heaps have separate ordering rules.
        let can_merge = !heap && self.can_merge_runs();
        let can_flush = can_merge && !rows.is_empty();
        let start_spill = self.spill.is_none() && self.memory.exceeds_sort_target(additional)
            && if can_merge { can_flush } else { row.can_spill(&self.keys) };
        if start_spill || self.memory.grow(additional).is_err() {
            if can_flush {
                self.flush_run(rows)?;
                return self.retain(rows, row, false);
            }
            let budget = self
                .spill_budget
                .filter(|_| self.spill.is_none() && self.runs.is_none())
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
    fn retain_best(&mut self, rows: &mut Vec<SortRow>, row: SortRow, n: usize, heap: &mut bool) -> Result<(), E> {
        let mut greater = |a: &SortRow,b: &SortRow| -> Result<bool,E> {
            (self.check)()?;
            Ok(compare(a,b,&self.keys)?.then_with(|| a.ordinal.cmp(&b.ordinal)).is_gt())
        };
        if !*heap {
            // Once N rows fit, switch to the heap before growing either
            // the vector or its payloads would force an external merge.
            let additional = Self::extra_slots(rows.len(), rows.capacity()).saturating_mul(size_of::<SortRow>())
                .saturating_add(row.retained_bytes());
            if rows.len() < n || (rows.len() < n.saturating_mul(2)
                && !self.memory.exceeds_sort_target(additional)
                && additional <= self.memory.remaining_bytes()) {
                return self.retain(rows, row, false);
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
        self.retain(rows, row, true)?;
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
                self.retain(&mut rows, first, false)?;
            }
            // Batch small window groups as in PG incremental sort. Sort
            // on all keys when a batch spans multiple prefixes: sorting
            // each prefix separately would also change peer permutations.
            // Non-window scans stay demand driven for an enclosing LIMIT.
            let minimum = if self.window_order { 32 } else { 1 };
            let demand = if self.prefix == 0 { max_rows } else { NonZeroUsize::MIN };
            // The instrumentation covers the whole sort, but each prefix
            // starts a new collection and builds its own heap.
            let mut heap = false;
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
                        // Finish this group's runs before reserving its lookahead.
                        if self.runs.is_some() || self.memory.grow(next.retained_bytes()).is_err() {
                            if !self.can_merge_runs() { return Err(MemoryLimit.into()); }
                            self.flush_run(&mut rows)?;
                            self.memory.grow(next.retained_bytes())?;
                        }
                        self.pending = Some(next);
                        break 'group;
                    }
                    // A large LIMIT + OFFSET may exceed memory before we have
                    // N candidates. Finish that group by merging all its runs.
                    if let Some(n) = self.bound.filter(|_| self.runs.is_none()) {
                        self.retain_best(&mut rows, next, n, &mut heap)?;
                    } else {
                        self.retain(&mut rows, next, false)?;
                    }
                }
            }
            self.stats.bytes = self.stats.bytes.max(self.memory.bytes());
            self.stats.spilled |= self.spill.is_some();
            if self.runs.is_some() {
                if !rows.is_empty() { self.flush_run(&mut rows)?; }
                let available = self.stats.bytes.saturating_sub(self.memory.bytes());
                self.runs.as_mut().ok_or(Error::InvalidProgram)?.prepare(
                    self.layout.len(), available, &mut self.memory, &self.keys, self.check,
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
            let mut remaining = self.memory.remaining_bytes().saturating_add(self.memory.bytes()) / 2;
            while out.len() < max_rows.get() {
                (self.check)()?;
                // Do not decode a whole batch of arbitrarily large text keys.
                if !self.signed {
                    let bytes = runs.head_bytes();
                    if !out.is_empty() && bytes > remaining { break; }
                    remaining = remaining.saturating_sub(bytes);
                }
                let Some(row) = runs.next(&self.keys)? else { break };
                out.push(row.into_values(None, self.layout)?);
            }
            if runs.is_empty() {
                self.runs = None;
                self.memory.resize(self.pending.as_ref().map_or(0, SortRow::retained_bytes))?;
                self.loaded = self.pending.is_none();
            }
            return Ok((!out.is_empty()).then_some(out));
        }
        let mut count = self.sorted.len().min(max_rows.get());
        if count == 0 {
            return Ok(None);
        }
        // Keep the first row that would cross the byte target encoded
        // until the next pull. Always make progress on a large first row.
        // The budget is already divided among parallel participants.
        if self.spill.is_some() {
            let mut remaining = self.memory.remaining_bytes().saturating_add(self.memory.bytes()) / 2;
            for (index, row) in self.sorted.as_slice()[..count].iter().enumerate() {
                let Some(left) = remaining.checked_sub(row.restored_bytes()) else {
                    count = index.max(1);
                    break;
                };
                remaining = left;
            }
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
