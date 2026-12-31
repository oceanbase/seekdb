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

//! A suspended group retains its state and the unread input selection.
//! Descriptors, parameters and the input stream are rebound for every pull.
use super::*;
use crate::operator::spill::SortRow;
use crate::Reservation;
use physical_plan::{GroupingSet, OperatorKind};
use sql_types::query::SetOperator;
use std::num::NonZeroUsize;

type Row = Vec<ScalarValue>;

pub(in crate::operator) struct GroupStream {
    phase: Phase,
    pending: ChunkCursor,
}

/// Decode with the child's own descriptor. A comparison layout can substitute
/// an anonymous record descriptor for a named type in the grouping keys.
struct Input<'a, 'stream, E> {
    child: &'a mut ColumnPull<'stream, E>,
    layout: &'a RowLayout,
    demand: NonZeroUsize,
}

impl<E: From<Error>> Input<'_, '_, E> {
    /// Blocking strategies consume the input before writing the first group.
    fn drain(
        self,
        check: &dyn Fn() -> Result<(), E>,
        mut visit: impl FnMut(Source<'_>) -> Result<(), E>,
    ) -> Result<(), E> {
        let mut chunk = DataChunk::default();
        while (self.child)(self.demand, &mut chunk)? == PullResult::Data {
            for position in chunk.rows().iter(chunk.physical_len()) {
                check()?;
                visit(Source::Columns(&chunk, self.layout, position))?;
            }
            chunk.clear();
        }
        Ok(())
    }
}

enum Phase {
    SortedSet(SortedSet),
    HashSet(HashedSet),
    Sorted(Ordered),
    Hash(Hashed),
    Grouping(Grouping),
    SingleKeys(SingleKeys),
    MultipleKeys(MultipleKeys),
}

impl GroupStream {
    pub(in crate::operator) fn open<T, I>(
        kind: &OperatorKind<T, I>,
        budget: &MemoryBudget,
        eval: physical_expr::EvalContext<'_>,
    ) -> Result<Self, Error> {
        let phase = match kind {
            OperatorKind::SetOp { hashed: false, .. } => Phase::SortedSet(SortedSet::new(budget)),
            OperatorKind::SetOp { hashed: true, .. } => Phase::HashSet(HashedSet::new(budget)),
            OperatorKind::Aggregate { hashed: true, .. } => Phase::Hash(Hashed::new(budget)),
            OperatorKind::Aggregate { sets, .. } if sets.is_empty() => {
                Phase::Sorted(Ordered::new(budget))
            }
            OperatorKind::Aggregate {
                input_layout,
                keys,
                sets,
                expressions,
                ..
            } => {
                let layout = comparison_layout(input_layout, keys, eval)?;
                if !physical_plan::hash_group_keys(sets, &layout, expressions) {
                    Phase::Grouping(Grouping::new(budget))
                } else if sets.len() == 1 {
                    Phase::SingleKeys(SingleKeys { pending: None })
                } else {
                    Phase::MultipleKeys(MultipleKeys::new(sets.len(), budget))
                }
            }
            _ => return Err(Error::InvalidProgram),
        };
        Ok(Self {
            phase,
            pending: ChunkCursor::default(),
        })
    }

    pub(in crate::operator) fn next<T, I, E: From<Error> + From<MemoryLimit>>(
        &mut self,
        kind: &OperatorKind<T, I>,
        child: &mut ColumnPull<'_, E>,
        params: &[ScalarValue],
        eval: physical_expr::EvalContext<'_>,
        budget: &MemoryBudget,
        check: &dyn Fn() -> Result<(), E>,
        max: NonZeroUsize,
        columns: &mut Columns<'_>,
    ) -> Result<(), E> {
        match kind {
            OperatorKind::SetOp {
                input_layout,
                keys,
                operator,
                ..
            } => {
                let layout = comparison_layout(input_layout, keys, eval)?;
                let bound = SortKey::bind_all(keys, &layout)?;
                let records = bound
                    .iter()
                    .any(|key| key.declaration.record_fields().is_some());
                let width = input_layout.len().checked_sub(1).ok_or(Error::MissingInput)?;
                while columns.is_empty() || self.pending.remaining() != 0 {
                    if self.pending.remaining() == 0 {
                        check()?;
                    }
                    let Some(position) = self.pending.advance(child, max)? else { break };
                    let chunk = self.pending.chunk();
                    let source = Source::Columns(chunk, input_layout, position);
                    let probe = source.value(InputSlot(width))?.truth().map_err(Error::from)?
                        == values::Truth::True;
                    let hit = match &mut self.phase {
                        Phase::SortedSet(state) => {
                            if state.probe(source, keys, &bound, probe, *operator)
                                .map_err(GroupError::into_operator::<E>)? {
                                SetHit::Current
                            } else {
                                SetHit::Skip
                            }
                        }
                        Phase::HashSet(state) => {
                            state.probe::<E>(source, keys, &layout, probe, *operator, records)?
                        }
                        _ => return Err(Error::InvalidProgram.into()),
                    };
                    let left = self.pending.remaining() + 1;
                    let more = match hit {
                        SetHit::Skip => true,
                        SetHit::Representative(values) => columns.append_group(values, left)?,
                        SetHit::Current => {
                            // Leave the private side flag behind. No result tuple
                            // is needed between the input and the column writers.
                            columns.limit_group(left);
                            columns.append_fields(width, |slot, writer| {
                                let vector = chunk.columns().get(slot).ok_or(Error::MissingInput)?;
                                Ok(writer.append_from(vector, position)?)
                            })?
                        }
                    };
                    if self.pending.remaining() == 0 { self.pending.clear(); }
                    if !more { break; }
                }
                Ok(())
            }
            OperatorKind::Aggregate {
                input,
                input_layout,
                keys,
                sets,
                expressions,
                ..
            } => {
                // A global or blocking aggregate consumes its entire input
                // even for FETCH 1. Sorted groups can instead stop at a boundary.
                // A transition may read session state or fail before the next
                // input row runs, even when the child alone can batch its rows.
                const INPUT_BATCH: NonZeroUsize = NonZeroUsize::new(64).unwrap();
                let consume_all = max < INPUT_BATCH
                    && (keys.is_empty() || !matches!(self.phase, Phase::Sorted(_)))
                    && !crate::operator::order::needs_row_order(input)
                    && !crate::operator::order::ordered_transition(input, expressions);
                let source = Input {
                    child,
                    layout: input_layout,
                    demand: if consume_all { INPUT_BATCH } else { max },
                };
                let layout = comparison_layout(input_layout, keys, eval)?;
                match &mut self.phase {
                    Phase::Sorted(state) => state.next(
                        source,
                        &mut self.pending,
                        keys,
                        &layout,
                        expressions,
                        params,
                        eval,
                        check,
                        columns,
                    ),
                    Phase::Hash(state) => state.next(
                        source,
                        sets,
                        keys,
                        &layout,
                        expressions,
                        params,
                        eval,
                        check,
                        budget,
                        columns,
                    ),
                    Phase::Grouping(state) => state.next(
                        source,
                        sets,
                        &layout,
                        expressions,
                        params,
                        eval,
                        check,
                        columns,
                    ),
                    Phase::SingleKeys(state) => state.next(
                        source,
                        &layout,
                        &sets[0].order,
                        expressions,
                        check,
                        budget,
                        columns,
                    ),
                    Phase::MultipleKeys(state) => {
                        state.next(source, sets, expressions, check, columns)
                    }
                    _ => Err(Error::InvalidProgram.into()),
                }
            }
            _ => Err(Error::InvalidProgram.into()),
        }
    }
}

struct SortedSet {
    previous: Option<Row>,
    memory: Reservation,
    right: usize,
    seen_left: bool,
}
impl SortedSet {
    fn new(budget: &MemoryBudget) -> Self {
        Self {
            previous: None,
            memory: budget.reserve(),
            right: 0,
            seen_left: false,
        }
    }
    fn probe(
        &mut self,
        source: Source<'_>,
        keys: &[SortKey],
        bound: &[BoundSortKey<'_>],
        left: bool,
        operator: SetOperator,
    ) -> Result<bool, GroupError> {
        if !match &self.previous {
            Some(key) => source.same_group(key, bound)?,
            None => false,
        } {
            let key = source.retain_keys(keys)?;
            self.memory.resize(row_bytes(&key))?;
            self.previous = Some(key);
            self.right = 0;
            self.seen_left = false;
        }
        if !left {
            self.right += 1;
            return Ok(false);
        }
        let keep = match operator {
            SetOperator::Intersect => !self.seen_left && self.right != 0,
            SetOperator::Except => !self.seen_left && self.right == 0,
            SetOperator::IntersectAll => self.right != 0,
            SetOperator::ExceptAll => self.right == 0,
            _ => return Err(Error::InvalidProgram.into()),
        };
        self.right = self.right.saturating_sub(1);
        self.seen_left = true;
        Ok(keep)
    }
}

enum SetHit<'a> {
    Skip,
    Current,
    Representative(&'a [ScalarValue]),
}

struct HashedSet {
    groups: tuple_hash::Table<(usize, Option<Row>)>,
    retained: Reservation,
    counts: std::collections::HashMap<Vec<u8>, usize>,
    key: Vec<u8>,
}
impl HashedSet {
    fn new(budget: &MemoryBudget) -> Self {
        Self {
            groups: tuple_hash::Table::new(budget),
            retained: budget.reserve(),
            counts: Default::default(),
            key: Vec::new(),
        }
    }
    fn probe<'a, E: From<Error> + From<MemoryLimit>>(
        &'a mut self,
        source: Source<'_>,
        keys: &[SortKey],
        layout: &RowLayout,
        probe: bool,
        operator: SetOperator,
        records: bool,
    ) -> Result<SetHit<'a>, E> {
        if records {
            // Record images retain the first left-side representative, including ALL.
            let intersect = matches!(operator, SetOperator::Intersect | SetOperator::IntersectAll);
            let (count, representative) =
                self.groups
                    .get_or_insert::<E>(source, layout, keys, || Ok(((0usize, None), 0)))?;
            if probe != intersect && representative.is_none() {
                let values = source.retain(InputSlot(0), layout.len() - 1)?;
                self.retained.grow(row_bytes(&values))?;
                *representative = Some(values);
            }
            if !probe {
                *count += 1;
                return Ok(SetHit::Skip);
            }
            return if probe_set_count(count, operator)? {
                Ok(SetHit::Representative(
                    representative.as_deref().ok_or(Error::InvalidProgram)?,
                ))
            } else {
                Ok(SetHit::Skip)
            };
        }
        tuple_key(&mut self.key, keys, source, layout)?;
        let keep = if let Some(count) = self.counts.get_mut(&self.key) {
            if !probe {
                *count += 1;
                return Ok(SetHit::Skip);
            }
            probe_set_count(count, operator)?
        } else {
            if !probe || operator == SetOperator::Except {
                self.retained
                    .grow(self.key.len() + 2 * size_of::<(Vec<u8>, usize)>())?;
                self.counts.insert(self.key.clone(), 1);
            }
            probe && matches!(operator, SetOperator::Except | SetOperator::ExceptAll)
        };
        Ok(if keep { SetHit::Current } else { SetHit::Skip })
    }
}

struct Ordered {
    group: Option<Group>,
    end: bool,
    memory: Reservation,
}
impl Ordered {
    fn new(budget: &MemoryBudget) -> Self {
        Self {
            group: None,
            end: false,
            memory: budget.reserve(),
        }
    }
    fn next<E: From<Error> + From<MemoryLimit>>(
        &mut self,
        input: Input<'_, '_, E>,
        pending: &mut ChunkCursor,
        keys: &[SortKey],
        layout: &RowLayout,
        exprs: &[AggregateExpr],
        params: &[ScalarValue],
        eval: physical_expr::EvalContext<'_>,
        check: &dyn Fn() -> Result<(), E>,
        columns: &mut Columns<'_>,
    ) -> Result<(), E> {
        // A global COUNT(*) needs only the cardinality after all filters.
        // Drain the normal child so effects, cancellation and selections
        // follow exactly the same path as other aggregates.
        let count_rows = match exprs {
            [AggregateExpr::CountAll] => true,
            [AggregateExpr::Call(call)] => call.is_row_count() && !call.is_partial(),
            _ => false,
        };
        if !self.end && keys.is_empty() && count_rows {
            let mut total = 0i64;
            let mut batch = DataChunk::default();
            loop {
                check()?;
                if (input.child)(input.demand, &mut batch)? == PullResult::End {
                    break;
                }
                total = total.checked_add(batch.logical_len() as i64)
                    .ok_or(Error::IntegerDomainOutOfRange)?;
                batch.clear();
            }
            self.end = true;
            columns.append_group(&[ScalarValue::bigint(total)], 1)?;
            return Ok(());
        }
        let bound_keys = SortKey::bind_all(keys, layout)?;
        while !self.end {
            if pending.remaining() == 0 {
                check()?;
            }
            let Some(position) = pending.peek(input.child, input.demand)? else {
                self.end = true;
                if self.group.is_none() && keys.is_empty() {
                    self.group = Some(Group::new(Vec::new(), exprs));
                }
                if let Some(last) = self.group.take() {
                    columns.limit_group(1);
                    last.finish(&mut self.memory, params, eval, keys, exprs, layout, check, columns)?;
                }
                self.memory.resize(0)?;
                break;
            };
            let source = Source::Columns(pending.chunk(), input.layout, position);
            if !self
                .group
                .as_ref()
                .map(|group| source.same_group(&group.key, &bound_keys))
                .transpose()?
                .unwrap_or(false)
            {
                if let Some(old) = self.group.take() {
                    // The key closes the previous group. Leave the transition
                    // (and the input position) for the next pull if it filled the output.
                    if !old.finish(
                        &mut self.memory, params, eval, keys, exprs, layout, check, columns,
                    )? {
                        self.memory.resize(0)?;
                        break;
                    }
                }
                let new = Group::new(source.retain_keys(keys)?, exprs);
                self.memory.resize(new.bytes())?;
                self.group = Some(new);
            }
            self.group
                .as_mut()
                .ok_or(Error::InvalidProgram)?
                .accumulate::<E>(source, exprs, layout, eval, &mut self.memory)?;
            pending.consume();
            if pending.remaining() == 0 { pending.clear(); }
        }
        Ok(())
    }
}

struct Hashed {
    pending: Option<Box<dyn Iterator<Item = (Option<usize>, Group)> + Send>>,
    payload: Reservation,
}
impl Hashed {
    fn new(budget: &MemoryBudget) -> Self {
        Self {
            pending: None,
            payload: budget.reserve(),
        }
    }
    fn next<E: From<Error> + From<MemoryLimit>>(
        &mut self,
        input: Input<'_, '_, E>,
        sets: &[GroupingSet],
        keys: &[SortKey],
        layout: &RowLayout,
        exprs: &[AggregateExpr],
        params: &[ScalarValue],
        eval: physical_expr::EvalContext<'_>,
        check: &dyn Fn() -> Result<(), E>,
        budget: &MemoryBudget,
        columns: &mut Columns<'_>,
    ) -> Result<(), E> {
        // Only keep the set index across pulls. Its descriptors belong to
        // the plan and are rebound, just like the ordinary grouping keys.
        let group_keys = |set: Option<usize>| match set {
            Some(i) => &sets[i].order[..sets[i].key_count],
            None => keys,
        };
        if self.pending.is_none() {
            let mut tables = Vec::new();
            let mut totals = Vec::new();
            if sets.is_empty() {
                tables.push((None, tuple_hash::Table::new(budget)));
            }
            for (index, set) in sets.iter().enumerate() {
                if set.key_count == 0 {
                    let group = Group::new(Vec::new(), exprs);
                    self.payload.grow(group.bytes())?;
                    totals.push((Some(index), group));
                } else {
                    tables.push((Some(index), tuple_hash::Table::new(budget)));
                }
            }
            self.payload.grow(size_of_val(tables.as_slice()) + size_of_val(totals.as_slice()))?;
            input.drain(check, |source| {
                for (index, table) in &mut tables {
                    let keys = group_keys(*index);
                    let group = table.get_or_insert::<E>(source, layout, keys, || {
                        let group = Group::new(source.retain_keys(keys)?, exprs);
                        let bytes = group.bytes();
                        Ok((group, bytes))
                    })?;
                    group.accumulate::<E>(source, exprs, layout, eval, &mut self.payload)?;
                }
                for (_, group) in &mut totals {
                    group.accumulate::<E>(source, exprs, layout, eval, &mut self.payload)?;
                }
                Ok(())
            })?;
            let keyed = tables.into_iter().flat_map(|(index, table)| {
                table.into_groups().map(move |group| (index, group))
            });
            self.pending = Some(Box::new(totals.into_iter().chain(keyed)));
        }
        for (index, group) in self.pending.as_mut().ok_or(Error::InvalidProgram)? {
            check()?;
            if !group.finish(
                &mut self.payload, params, eval, group_keys(index), exprs, layout, check, columns,
            )? {
                break;
            }
        }
        Ok(())
    }
}

struct SingleKeys {
    pending: Option<Box<dyn Iterator<Item = Row> + Send>>,
}
impl SingleKeys {
    fn next<E: From<Error> + From<MemoryLimit>>(
        &mut self,
        input: Input<'_, '_, E>,
        layout: &RowLayout,
        keys: &[SortKey],
        exprs: &[AggregateExpr],
        check: &dyn Fn() -> Result<(), E>,
        budget: &MemoryBudget,
        columns: &mut Columns<'_>,
    ) -> Result<(), E> {
        if self.pending.is_none() {
            let mut groups = tuple_hash::Table::new(budget);
            input.drain(check, |source| {
                groups.get_or_insert::<E>(source, layout, keys, || {
                    let values = source.retain_keys(keys)?;
                    let bytes = row_bytes(&values);
                    Ok((values, bytes))
                })?;
                Ok(())
            })?;
            self.pending = Some(Box::new(groups.into_groups()));
        }
        for key in self.pending.as_mut().ok_or(Error::InvalidProgram)? {
            check()?;
            let group = Group::new(key, exprs);
            if !group.emit(keys, exprs, None, columns)? {
                break;
            }
        }
        Ok(())
    }
}

struct MultipleKeys {
    groups: Vec<std::collections::HashMap<Option<i64>, ScalarValue>>,
    retained: Reservation,
    loaded: bool,
    set: usize,
    pending: Vec<(Option<i64>, ScalarValue)>,
}
impl MultipleKeys {
    fn new(count: usize, budget: &MemoryBudget) -> Self {
        Self {
            groups: (0..count).map(|_| Default::default()).collect(),
            retained: budget.reserve(),
            loaded: false,
            set: 0,
            pending: Vec::new(),
        }
    }
    fn next<E: From<Error> + From<MemoryLimit>>(
        &mut self,
        input: Input<'_, '_, E>,
        sets: &[GroupingSet],
        exprs: &[AggregateExpr],
        check: &dyn Fn() -> Result<(), E>,
        columns: &mut Columns<'_>,
    ) -> Result<(), E> {
        let sets: Vec<_> = sets
            .iter()
            .filter(|s| s.key_count == 0)
            .chain(sets.iter().filter(|s| s.key_count != 0))
            .collect();
        if !self.loaded {
            input.drain(check, |source| {
                for (map, set) in self.groups.iter_mut().zip(&sets) {
                    if set.key_count == 0 {
                        continue;
                    }
                    let value = source.value(set.order[0].slot)?;
                    if let std::collections::hash_map::Entry::Vacant(entry) =
                        map.entry(value.as_i64().map_err(Error::from)?)
                    {
                        self.retained
                            .grow(4 * size_of::<(Option<i64>, ScalarValue)>())?;
                        entry.insert(value.into_owned());
                    }
                }
                Ok(())
            })?;
            self.loaded = true;
        }
        while let Some(set) = sets.get(self.set) {
            check()?;
            if set.key_count == 0 {
                // An empty grouping set has exactly one group, even on
                // empty input. No keys from another set can be forwarded.
                let group = Group::new(Vec::new(), exprs);
                self.set += 1;
                if !group.emit(&[], exprs, None, columns)? {
                    break;
                }
                continue;
            }
            let key = set.order[0];
            if self.pending.is_empty() {
                self.pending
                    .extend(std::mem::take(&mut self.groups[self.set]));
                // Independent grouping sets preserve their own order.
                self.pending.sort_unstable_by_key(|(v, _)| {
                    (
                        v.is_none() == key.nulls_first,
                        if key.descending { *v } else { v.map(|n| !n) },
                    )
                });
            }
            while let Some((_, value)) = self.pending.pop() {
                let group = Group::new(vec![value], exprs);
                if !group.emit(&[key], exprs, None, columns)? {
                    if self.pending.is_empty() {
                        self.set += 1;
                    }
                    return Ok(());
                }
            }
            self.set += 1;
        }
        Ok(())
    }
}

struct Grouping {
    rows: Vec<SortRow>,
    retained: Reservation,
    memory: Reservation,
    loaded: bool,
    set: usize,
    cursor: usize,
}
impl Grouping {
    fn new(budget: &MemoryBudget) -> Self {
        Self {
            rows: Vec::new(),
            retained: budget.reserve(),
            memory: budget.reserve(),
            loaded: false,
            set: 0,
            cursor: 0,
        }
    }
    fn next<E: From<Error> + From<MemoryLimit>>(
        &mut self,
        input: Input<'_, '_, E>,
        sets: &[GroupingSet],
        layout: &RowLayout,
        exprs: &[AggregateExpr],
        params: &[ScalarValue],
        eval: physical_expr::EvalContext<'_>,
        check: &dyn Fn() -> Result<(), E>,
        columns: &mut Columns<'_>,
    ) -> Result<(), E> {
        if !self.loaded {
            input.drain(check, |source| {
                // This strategy sorts the same tuples under multiple key
                // orders, so the input must survive the end of the child.
                let values = source.retain(InputSlot(0), layout.len())?;
                let row = SortRow::new(values, self.rows.len());
                self.retained.reserve_slot(&mut self.rows)?;
                self.retained.grow(row.retained_bytes())?;
                self.rows.push(row);
                Ok(())
            })?;
            self.loaded = true;
        }
        let mut more = true;
        while self.set < sets.len() && more {
            check()?;
            let spec = &sets[self.set];
            let keys = &spec.order[..spec.key_count];
            let bound = SortKey::bind_all(&spec.order, layout)?;
            if self.cursor == 0 {
                if !bound.is_empty() {
                    crate::operator::sort::sort(&mut self.rows, &bound, check)?;
                }
            }
            // Only the empty grouping set produces a group on empty input.
            if !self.rows.is_empty() || keys.is_empty() {
                let first = self
                    .rows
                    .get(self.cursor)
                    .map(SortRow::values)
                    .transpose()?
                    .unwrap_or_default();
                let mut group = Group::new(Source::Stored(first).retain_keys(keys)?, exprs);
                self.memory.resize(group.bytes())?;
                while let Some(row) = self.rows.get(self.cursor) {
                    if self.cursor.is_multiple_of(1024) {
                        check()?;
                    }
                    let source = Source::Stored(row.values()?);
                    if !source.same_group(&group.key, &bound[..keys.len()])? {
                        break;
                    }
                    group.accumulate::<E>(source, exprs, layout, eval, &mut self.memory)?;
                    self.cursor += 1;
                }
                more = group.finish(
                    &mut self.memory, params, eval, keys, exprs, layout, check, columns,
                )?;
                self.memory.resize(0)?;
            }
            if self.cursor == self.rows.len() {
                self.set += 1;
                self.cursor = 0;
            }
        }
        Ok(())
    }
}
