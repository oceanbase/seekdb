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
use std::sync::Arc;
use std::vec::IntoIter;

use physical_plan::{BoundSortKey, SortKey};
use physical_expr::Error;
use sql_types::RowLayout;
use values::{NullOrder, ScalarValue};

use crate::operator::spill::{
    MergeHeap, RowCodec, RunReader, RunWriter, SortRow, SpillPartition, SpillQuota, SpillStore,
    SPILL_BLOCK_SIZE,
};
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
        if declaration.oid() == sql_types::Oid::RECORD_ARRAY {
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum SortStrategy {
    /// Keys stay in memory; large non-key payloads are written to a
    /// partition and restored on output. The default, unchanged path.
    PayloadOffload,
    /// Whole rows are written as sorted runs and merged. Selected when the
    /// keys and row metadata alone no longer fit the sort target, which is
    /// where PostgreSQL switches its tuplesort to external merge.
    ExternalMerge,
}

/// Bytes a push would add: the slot growth of the row vector plus the row
/// itself. Also returns the capacity the vector grows to.
#[inline]
fn growth(rows: &Vec<SortRow>, row: &SortRow) -> (usize, usize) {
    let capacity = rows.capacity();
    let target = if rows.len() == capacity {
        capacity.saturating_mul(2).max(4)
    } else {
        capacity
    };
    let added_slots = (target - capacity).saturating_mul(size_of::<SortRow>());
    (added_slots.saturating_add(row.retained_bytes()), target)
}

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
    spill_budget: Option<&'a SpillQuota>,
    spill_store: Option<Arc<SpillStore>>,
    spill: Option<SpillPartition>,
    codec: RowCodec,
    strategy: SortStrategy,
    runs: Vec<RunReader>,
    // Runs sorted from the input, for EXPLAIN's run count.
    runs_written: usize,
    // I/O of the runs an intermediate merge consumed; the final heap only
    // sees the runs of its own pass.
    intermediate: crate::operator::spill::SpillStats,
    // Slot bytes the row vector charged beyond its growth target. A push
    // charges `(target - capacity) * size_of::<SortRow>()`, so the vector
    // owes `capacity * size_of::<SortRow>()` plus this excess; both are
    // released when the buffer becomes a run.
    slot_excess: usize,
    merge: Option<MergeHeap<'a>>,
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
            stats: crate::operator::SortStats {
                bounded: false,
                bytes: 0,
                disk_bytes: 0,
                spilled: false,
                spill: None,
            },
            pending: None,
            keys: SortKey::bind_all(keys, layout)?,
            layout,
            signed: layout.columns().iter().all(|column| column.sql_type.is_signed_integer()),
            check,
            sorted: Vec::new().into_iter(),
            memory: memory.reserve(),
            spill_budget: memory.spill.as_ref(),
            spill_store: memory.spill_store.clone(),
            spill: None,
            codec: RowCodec::new(layout.clone()),
            strategy: SortStrategy::PayloadOffload,
            runs: Vec::new(),
            runs_written: 0,
            intermediate: Default::default(),
            slot_excess: 0,
            merge: None,
        })
    }

    pub(super) fn with_prefix(mut self, prefix: usize) -> Result<Self, Error> {
        if prefix > self.keys.len() { return Err(Error::InvalidRow); }
        self.prefix = prefix;
        Ok(self)
    }

    fn retain(&mut self, rows: &mut Vec<SortRow>, mut row: SortRow) -> Result<(), E> {
        if self.strategy == SortStrategy::ExternalMerge {
            return self.retain_run(rows, row);
        }
        if let Some(spill) = &mut self.spill {
            row.spill(spill, &self.keys, self.layout)?;
        }
        let capacity = rows.capacity();
        let (additional, target) = growth(rows, &row);
        // `work_mem` is the soft target of a sort, like PostgreSQL's tuplesort:
        // past it the payloads move to a partition and the keys stay in
        // memory; when nothing can be offloaded, or the keys alone still do
        // not fit, the rows become sorted runs and a merge. The statement
        // limit binds the same way. An incremental sort streams one group
        // at a time and cannot merge, so past the target it only offloads.
        if self.memory.exceeds_sort_target(additional) || self.memory.grow(additional).is_err() {
            let offloaded = self.offload_payloads(rows, &mut row)?;
            if self.can_merge_externally() && (!offloaded || self.memory.exceeds_sort_target(0)) {
                return self.switch_to_external_merge(rows, row);
            }
            if !offloaded {
                self.memory.grow(additional).map_err(E::from)?;
            }
        }
        if target > capacity {
            rows.try_reserve_exact(target - rows.len())
                .map_err(|_| MemoryLimit)?;
            let excess = (rows.capacity() - target).saturating_mul(size_of::<SortRow>());
            self.memory.grow(excess)?;
            self.slot_excess += excess;
        }
        rows.push(row);
        Ok(())
    }

    /// Keep the sort in memory by moving the spillable payloads of the
    /// buffered rows and the new row to the payload partition. Returns
    /// `Ok(false)` when nothing can be offloaded or the keys alone still do
    /// not fit; the caller then falls back to external merge.
    fn offload_payloads(&mut self, rows: &mut Vec<SortRow>, row: &mut SortRow) -> Result<bool, E> {
        let spillable = row.can_spill(&self.keys, self.layout)
            || rows.iter().any(|row| row.can_spill(&self.keys, self.layout));
        if !spillable {
            return Ok(false);
        }
        if self.spill.is_none() {
            let (Some(budget), Some(store)) = (self.spill_budget, self.spill_store.clone()) else {
                return Ok(false);
            };
            let mut file = store.create_partition(budget)?;
            for buffered in rows.iter_mut() {
                (self.check)()?;
                let before = buffered.retained_bytes();
                buffered.spill(&mut file, &self.keys, self.layout)?;
                let after = buffered.retained_bytes();
                if after < before {
                    self.memory.release(before - after);
                } else {
                    self.memory.grow(after - before)?;
                }
            }
            self.spill = Some(file);
        }
        let Some(file) = self.spill.as_mut() else {
            return Ok(false);
        };
        row.spill(file, &self.keys, self.layout)?;
        let (additional, _) = growth(rows, row);
        Ok(self.memory.grow(additional).is_ok())
    }

    /// Payload offload cannot hold this sort: the keys and row metadata
    /// alone exceed the target. Fall back to sorted runs and a merge, as
    /// PostgreSQL does once a tuple no longer fits in `work_mem`. Only a
    /// plain, unbounded sort can merge externally; top-N, window and prefix
    /// sorts keep their existing memory error.
    fn switch_to_external_merge(&mut self, rows: &mut Vec<SortRow>, row: SortRow) -> Result<(), E> {
        if !self.can_merge_externally() {
            return Err(MemoryLimit.into());
        }
        // The new row may already point into the payload partition, which
        // the runs replace: bring it back whole before the partition goes.
        // Encoding it once also reports a layout the codec cannot write
        // (arrays, records) before any run exists or comparison runs.
        let ordinal = row.ordinal;
        let values = row.into_values(self.spill.as_mut(), self.layout)?;
        let mut probe = Vec::new();
        self.codec.encode(&values, &mut probe)?;
        let row = SortRow::new(values, ordinal, self.signed)?;
        self.strategy = SortStrategy::ExternalMerge;
        self.write_run(rows)?;
        self.spill = None;
        self.retain_run(rows, row)
    }

    /// Only a plain sort over one group merges externally. Incremental
    /// (prefix) sorts stream one group at a time and keep their in-memory
    /// path; top-N and window sorts give up their heap or peer policy when
    /// the rows do not fit, which is still better than failing.
    fn can_merge_externally(&self) -> bool {
        self.prefix == 0 && self.spill_budget.is_some() && self.spill_store.is_some()
    }

    /// Runs merged at once. Every run keeps one resident row, so the fan-in
    /// is the sort target split over rows of the average encoded size, with
    /// room left for the read buffers; PostgreSQL caps its merge order the
    /// same way and merges in more passes when there are more runs.
    fn fan_in(&self, runs: &[RunReader]) -> usize {
        const MAX_FAN_IN: usize = 256;
        let rows: u64 = runs.iter().map(|run| run.summary().rows_written).sum();
        let bytes: u64 = runs.iter().map(|run| run.summary().bytes_written).sum();
        // Every run keeps its head row decoded in memory: one `ScalarValue`
        // per column plus the payload, which the encoded run measures.
        let average = bytes.div_ceil(rows.max(1)).max(1) as usize
            + self.layout.len().saturating_mul(size_of::<ScalarValue>())
            + size_of::<(u64, Vec<ScalarValue>)>();
        let target = self.memory.sort_target().unwrap_or(usize::MAX);
        (target / 2 / average).clamp(2, MAX_FAN_IN)
    }

    /// Merge `runs` in as few passes as the fan-in allows. Runs beyond one
    /// pass are merged pairwise into new runs first, preserving each row's
    /// ordinal so later passes stay stable.
    fn merge_runs(&mut self, mut runs: Vec<RunReader>) -> Result<MergeHeap<'a>, E> {
        let fan_in = self.fan_in(&runs);
        let mut passes = 0;
        while runs.len() > fan_in {
            let mut merged = Vec::with_capacity(runs.len().div_ceil(fan_in));
            let mut rest = runs.into_iter();
            while let Some(first) = rest.next() {
                let mut group = vec![first];
                for _ in 1..fan_in {
                    match rest.next() {
                        Some(run) => group.push(run),
                        None => break,
                    }
                }
                merged.push(if group.len() == 1 { group.pop().ok_or(Error::InvalidRow)? } else { self.merge_into_run(group)? });
            }
            runs = merged;
            passes += 1;
            (self.check)()?;
        }
        let read_ahead = self.read_ahead(runs.len());
        let mut heap = MergeHeap::new(runs, self.keys.clone(), read_ahead, &mut self.memory)?;
        // The last pass only merges when the intermediate passes left more
        // than one run behind.
        let passes = passes + u32::from(heap.runs() > 1);
        if passes > 0 {
            heap.set_passes(passes);
        }
        heap.set_input_runs(self.runs_written);
        Ok(heap)
    }

    /// Merge `group` into one new run on disk.
    fn merge_into_run(&mut self, group: Vec<RunReader>) -> Result<RunReader, E> {
        let read_ahead = self.read_ahead(group.len());
        let mut heap = MergeHeap::new(group, self.keys.clone(), read_ahead, &mut self.memory)?;
        let budget = self.spill_budget.ok_or(MemoryLimit)?;
        let store = self.spill_store.as_ref().ok_or(MemoryLimit)?;
        let mut writer = RunWriter::new(store.create_partition(budget)?, self.codec.clone());
        while let Some((ordinal, row)) = heap.next_row(&mut self.memory)? {
            (self.check)()?;
            writer.write_row(ordinal, &row)?;
        }
        // The runs consumed here are read by no later pass; their I/O
        // belongs to the statement totals.
        self.intermediate.add(&heap.into_stats());
        Ok(writer.finish()?)
    }

    /// Bytes to read ahead per run. Like PostgreSQL's tape buffers, the run
    /// buffers live outside the reservation, so their total is bounded to an
    /// eighth of the sort target instead of one block per run.
    fn read_ahead(&self, runs: usize) -> usize {
        const MIN_READ_AHEAD: usize = 512;
        match self.memory.sort_target() {
            Some(target) => (target / 8 / runs.max(1)).clamp(MIN_READ_AHEAD, SPILL_BLOCK_SIZE),
            None => SPILL_BLOCK_SIZE,
        }
    }

    /// Sort the buffer and append it as one run. Rows are written whole, so
    /// payloads already offloaded are restored first; the payload partition
    /// is not needed once its rows are in a run.
    fn write_run(&mut self, rows: &mut Vec<SortRow>) -> Result<(), E> {
        if rows.is_empty() {
            return Ok(());
        }
        self.stats.bytes = self.stats.bytes.max(self.memory.bytes());
        // Same policy as the in-memory path: window and record sorts order
        // peers by image, the plain sort by arrival.
        if self.window_order || self.keys.iter().any(|k| k.declaration.record_fields().is_some()) {
            peer_sort::sort(rows, &self.keys, self.check)?;
        } else {
            sort(rows, &self.keys, self.check)?;
        }
        let budget = self.spill_budget.ok_or(MemoryLimit)?;
        let store = self.spill_store.as_ref().ok_or(MemoryLimit)?;
        let mut writer = RunWriter::new(store.create_partition(budget)?, self.codec.clone());
        for row in rows.drain(..) {
            (self.check)()?;
            let retained = row.retained_bytes();
            let ordinal = row.ordinal;
            let values = row.into_values(self.spill.as_mut(), self.layout)?;
            writer.write_row(ordinal as u64, &values)?;
            self.memory.release(retained);
        }
        let run = writer.finish()?;
        // The input runs are the whole sort on disk at once; later merges
        // only consume them, so this is the peak a merge reaches.
        self.stats.disk_bytes += run.summary().bytes_written;
        self.runs.push(run);
        self.runs_written += 1;
        let slots = rows
            .capacity()
            .saturating_mul(size_of::<SortRow>())
            .saturating_add(std::mem::take(&mut self.slot_excess));
        *rows = Vec::new();
        self.memory.release(slots);
        Ok(())
    }

    /// Buffer rows for the next run. The buffer becomes a run when the next
    /// row would cross the sort target (or the memory limit when no target
    /// is set), so each run is about the size of the in-memory sort.
    fn retain_run(&mut self, rows: &mut Vec<SortRow>, row: SortRow) -> Result<(), E> {
        let (additional, _) = growth(rows, &row);
        if rows.is_empty()
            || self.memory.exceeds_sort_target(additional)
            || self.memory.grow(additional).is_err()
        {
            self.write_run(rows)?;
            let (additional, _) = growth(rows, &row);
            self.memory.grow(additional)?;
        }
        let (_, target) = growth(rows, &row);
        if target > rows.capacity() {
            rows.try_reserve_exact(target - rows.len())
                .map_err(|_| MemoryLimit)?;
            let excess = (rows.capacity() - target).saturating_mul(size_of::<SortRow>());
            self.memory.grow(excess)?;
            self.slot_excess += excess;
        }
        rows.push(row);
        Ok(())
    }

    // Keep a max heap of the best N rows. Input ordinals break ties in
    // exactly the same way as the unbounded sort across batch boundaries.
    fn retain_best(&mut self, rows: &mut Vec<SortRow>, row: SortRow, n: usize) -> Result<(), E> {
        if self.strategy == SortStrategy::ExternalMerge {
            // The heap never formed: every row is sorted and the Limit
            // above takes what it needs.
            return self.retain_run(rows, row);
        }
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
                // A discarded candidate's payload stays in the partition
                // and keeps counting against temp_file_limit, like any
                // other bytes PostgreSQL has written to a temporary file.
                let discarded = rows.swap_remove(0);
                self.memory.release(discarded.retained_bytes());
                sift(rows,0,&mut greater)?;
            }
        }
        if !greater(&rows[0], &row)? {return Ok(());}
        self.memory.release(rows[0].retained_bytes());
        rows.swap_remove(0);
        self.retain(rows,row)?;
        // A row far larger than the heap can still take the sort to runs;
        // the heap is gone then and the Limit above takes what it needs.
        if self.strategy == SortStrategy::ExternalMerge {
            return Ok(());
        }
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
            if self.strategy == SortStrategy::ExternalMerge {
                self.write_run(&mut rows)?;
                self.spill = None;
                self.stats.spilled = true;
                if !self.runs.is_empty() {
                    let runs = std::mem::take(&mut self.runs);
                    let merge = self.merge_runs(runs)?;
                    // Until the merge has been read, report the runs written so far.
                    let mut stats = merge.stats();
                    stats.add(&self.intermediate);
                    self.stats.spill = Some(stats);
                    self.merge = Some(merge);
                }
            } else {
                self.stats.bytes = self.stats.bytes.max(self.memory.bytes());
                self.stats.spilled |= self.spill.is_some();
                if let Some(spill) = &self.spill {
                    self.stats.spill = Some(spill.summary());
                }
                // Equal records may have different images. DISTINCT observes
                // which peer represents the group, just as a window can.
                if self.window_order || self.keys.iter().any(|k| k.declaration.record_fields().is_some()) {
                    peer_sort::sort(&mut rows, &self.keys, self.check)?;
                } else {
                    sort(&mut rows, &self.keys[self.prefix..], self.check)?;
                }
                self.sorted = rows.into_iter();
            }
        }
        (self.check)()?;
        if self.merge.is_some() {
            return self.emit_merged(max_rows);
        }
        (self.check)()?;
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
            if let Some(spill) = &self.spill {
                self.stats.spill = Some(spill.summary());
            }
            self.spill = None;
        }
        Ok(Some(out))
    }

    /// Pull merged rows straight from the runs. Each row already carries its
    /// whole payload, so there is nothing to restore.
    fn emit_merged(&mut self, max_rows: NonZeroUsize) -> Result<Option<Vec<Vec<ScalarValue>>>, E> {
        let merge = self.merge.as_mut().ok_or(Error::InvalidRow)?;
        let mut out = Vec::new();
        while out.len() < max_rows.get() {
            (self.check)()?;
            let Some((_, row)) = merge.next_row(&mut self.memory)? else {
                break;
            };
            out.push(row);
        }
        if out.len() < max_rows.get() {
            // The merge is exhausted; keep the final read counters for
            // EXPLAIN. The input was consumed before the merge started, so
            // `loaded` stays set and the next call returns EOF without
            // pulling from the child again.
            let mut stats = self.merge.take().ok_or(Error::InvalidRow)?.into_stats();
            stats.add(&self.intermediate);
            self.stats.spill = Some(stats);
        }
        Ok((!out.is_empty()).then_some(out))
    }
}
