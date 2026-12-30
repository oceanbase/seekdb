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

//! Group state owns only keys, intermediate values and memory reservations.
//! Descriptors, parameters and the input stream are rebound for every pull.
use super::*;
use crate::operator::query::Batch;
use crate::operator::spill::SortRow;
use crate::Reservation;
use physical_plan::{GroupingSet, OperatorKind};
use sql_types::query::SetOperator;
use std::num::NonZeroUsize;

type Row = Vec<ScalarValue>;

pub(in crate::operator) struct GroupStream(Phase);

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
        Ok(Self(match kind {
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
        }))
    }

    pub(in crate::operator) fn next<T, I, E: From<Error> + From<MemoryLimit>>(
        &mut self,
        kind: &OperatorKind<T, I>,
        child: &mut Pull<'_, E>,
        params: &[ScalarValue],
        eval: physical_expr::EvalContext<'_>,
        budget: &MemoryBudget,
        check: &dyn Fn() -> Result<(), E>,
        max: NonZeroUsize,
    ) -> Batch<E> {
        match kind {
            OperatorKind::SetOp {
                input_layout,
                keys,
                operator,
                ..
            } => {
                let layout = comparison_layout(input_layout, keys, eval)?;
                match &mut self.0 {
                    Phase::SortedSet(state) => {
                        state.next(child, keys, &layout, *operator, check, max)
                    }
                    Phase::HashSet(state) => {
                        state.next(child, keys, &layout, *operator, check, max)
                    }
                    _ => Err(Error::InvalidProgram.into()),
                }
            }
            OperatorKind::Aggregate {
                input,
                input_layout,
                keys,
                sets,
                expressions,
                ..
            } => {
                // A global aggregate consumes the entire input even for FETCH 1.
                // A transition may read session state or fail before the next
                // input row runs, even when the child alone can batch its rows.
                const INPUT_BATCH: NonZeroUsize = NonZeroUsize::new(64).unwrap();
                let consume_all = max < INPUT_BATCH && keys.is_empty() && sets.is_empty()
                    && !crate::operator::projection::needs_row_order(input)
                    && !crate::operator::projection::ordered_transition(input, expressions);
                let child = &mut |request: NonZeroUsize| {
                    child(if consume_all { request.max(INPUT_BATCH) } else { request })
                };
                let layout = comparison_layout(input_layout, keys, eval)?;
                match &mut self.0 {
                    Phase::Sorted(state) => {
                        state.next(child, keys, &layout, expressions, params, eval, check, max)
                    }
                    Phase::Hash(state) => state.next(
                        child,
                        !sets.is_empty(),
                        keys,
                        &layout,
                        expressions,
                        params,
                        eval,
                        check,
                        budget,
                        max,
                    ),
                    Phase::Grouping(state) => {
                        state.next(child, sets, &layout, expressions, params, eval, check, max)
                    }
                    Phase::SingleKeys(state) => state.next(
                        child,
                        &layout,
                        &sets[0].order,
                        expressions,
                        check,
                        budget,
                        max,
                    ),
                    Phase::MultipleKeys(state) => state.next(child, sets, expressions, check, max),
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
    fn next<E: From<Error> + From<MemoryLimit>>(
        &mut self,
        child: &mut Pull<'_, E>,
        keys: &[SortKey],
        layout: &RowLayout,
        operator: SetOperator,
        check: &dyn Fn() -> Result<(), E>,
        max: NonZeroUsize,
    ) -> Batch<E> {
        let bound = SortKey::bind_all(keys, layout)?;
        loop {
            check()?;
            let Some(rows) = child(max)? else {
                return Ok(None);
            };
            let mut output = Vec::new();
            for mut row in rows {
                let left = row
                    .pop()
                    .ok_or(Error::MissingInput)?
                    .truth()
                    .map_err(Error::from)?
                    == values::Truth::True;
                if !match &self.previous {
                    Some(key) => same_group(key, &row, &bound)?,
                    None => false,
                } {
                    self.memory.resize(row_bytes(&row))?;
                    self.previous = Some(row.clone());
                    self.right = 0;
                    self.seen_left = false;
                }
                if !left {
                    self.right += 1;
                    continue;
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
                if keep {
                    output.push(row);
                }
            }
            if !output.is_empty() {
                return Ok(Some(output));
            }
        }
    }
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
    fn next<E: From<Error> + From<MemoryLimit>>(
        &mut self,
        child: &mut Pull<'_, E>,
        keys: &[SortKey],
        layout: &RowLayout,
        operator: SetOperator,
        check: &dyn Fn() -> Result<(), E>,
        max: NonZeroUsize,
    ) -> Batch<E> {
        if keys.iter().any(|k| {
            layout
                .column(k.slot.0)
                .is_some_and(|c| c.sql_type.record_fields().is_some())
        }) {
            // Record images retain the first left-side representative, including ALL.
            let intersect = matches!(operator, SetOperator::Intersect | SetOperator::IntersectAll);
            loop {
                check()?;
                let Some(rows) = child(max)? else {
                    return Ok(None);
                };
                let mut output = Vec::new();
                for mut row in rows {
                    let probe = row
                        .pop()
                        .ok_or(Error::MissingInput)?
                        .truth()
                        .map_err(Error::from)?
                        == values::Truth::True;
                    let (count, representative) =
                        self.groups
                            .get_or_insert::<E>(&row, layout, keys, || Ok(((0usize, None), 0)))?;
                    if probe != intersect && representative.is_none() {
                        self.retained.grow(row_bytes(&row))?;
                        *representative = Some(row);
                    }
                    if !probe {
                        *count += 1;
                        continue;
                    }
                    if probe_set_count(count, operator)? {
                        output.push(
                            representative
                                .as_ref()
                                .ok_or(Error::InvalidProgram)?
                                .clone(),
                        );
                    }
                }
                if !output.is_empty() {
                    return Ok(Some(output));
                }
            }
        }
        loop {
            check()?;
            let Some(rows) = child(max)? else {
                return Ok(None);
            };
            let mut output = Vec::new();
            for mut row in rows {
                let left = row
                    .pop()
                    .ok_or(Error::MissingInput)?
                    .truth()
                    .map_err(Error::from)?
                    == values::Truth::True;
                tuple_key(&mut self.key, keys, &row)?;
                let keep = if let Some(count) = self.counts.get_mut(&self.key) {
                    if !left {
                        *count += 1;
                        continue;
                    }
                    probe_set_count(count, operator)?
                } else {
                    if !left || operator == SetOperator::Except {
                        self.retained
                            .grow(self.key.len() + 2 * size_of::<(Vec<u8>, usize)>())?;
                        self.counts.insert(self.key.clone(), 1);
                    }
                    left && matches!(operator, SetOperator::Except | SetOperator::ExceptAll)
                };
                if keep {
                    output.push(row);
                }
            }
            if !output.is_empty() {
                return Ok(Some(output));
            }
        }
    }
}

struct Ordered {
    pending: std::vec::IntoIter<Row>,
    group: Option<Group>,
    end: bool,
    memory: Reservation,
    held: Reservation,
}
impl Ordered {
    fn new(budget: &MemoryBudget) -> Self {
        Self {
            pending: Default::default(),
            group: None,
            end: false,
            memory: budget.reserve(),
            held: budget.reserve(),
        }
    }
    fn next<E: From<Error> + From<MemoryLimit>>(
        &mut self,
        child: &mut Pull<'_, E>,
        keys: &[SortKey],
        layout: &RowLayout,
        exprs: &[AggregateExpr],
        params: &[ScalarValue],
        eval: physical_expr::EvalContext<'_>,
        check: &dyn Fn() -> Result<(), E>,
        max: NonZeroUsize,
    ) -> Batch<E> {
        let bound_keys = SortKey::bind_all(keys, layout)?;
        {
            if self.end {
                return Ok(None);
            }
            let mut out = Vec::new();
            while out.len() < max.get() {
                let Some(row) = self.pending.next() else {
                    check()?;
                    if let Some(batch) = child(max)? {
                        self.held.resize(batch.capacity() * size_of::<Row>())?;
                        for row in &batch {
                            self.held.grow(row_bytes(row))?;
                        }
                        self.pending = batch.into_iter();
                        continue;
                    }
                    self.end = true;
                    self.pending = Default::default();
                    self.held.resize(0)?;
                    if self.group.is_none() && keys.is_empty() {
                        self.group = Some(Group {
                            key: Vec::new(),
                            states: std::iter::repeat_with(State::default)
                                .take(exprs.len())
                                .collect(),
                        });
                    }
                    if let Some(last) = self.group.take() {
                        out.push(last.finish(
                            &mut self.memory,
                            params,
                            eval,
                            keys,
                            exprs,
                            layout,
                            check,
                        )?);
                    }
                    self.memory.resize(0)?;
                    break;
                };
                self.held.release(row_bytes(&row));
                if !self
                    .group
                    .as_ref()
                    .map(|g| same_group(&g.key, &row, &bound_keys))
                    .transpose()?
                    .unwrap_or(false)
                {
                    let new = Group::new(&row, keys, exprs)?;
                    if let Some(old) = self.group.take() {
                        out.push(old.finish(
                            &mut self.memory,
                            params,
                            eval,
                            keys,
                            exprs,
                            layout,
                            check,
                        )?);
                    }
                    self.memory.resize(new.bytes())?;
                    self.group = Some(new);
                }
                self.group.as_mut().unwrap().accumulate::<E>(
                    &row,
                    exprs,
                    layout,
                    eval,
                    &mut self.memory,
                )?;
            }
            Ok((!out.is_empty()).then_some(out))
        }
    }
}

struct Hashed {
    pending: Option<Box<dyn Iterator<Item = Group> + Send>>,
    payload: Reservation,
    total: Option<Group>,
}
impl Hashed {
    fn new(budget: &MemoryBudget) -> Self {
        Self {
            pending: None,
            payload: budget.reserve(),
            total: None,
        }
    }
    fn next<E: From<Error> + From<MemoryLimit>>(
        &mut self,
        child: &mut Pull<'_, E>,
        include_total: bool,
        keys: &[SortKey],
        layout: &RowLayout,
        exprs: &[AggregateExpr],
        params: &[ScalarValue],
        eval: physical_expr::EvalContext<'_>,
        check: &dyn Fn() -> Result<(), E>,
        budget: &MemoryBudget,
        max: NonZeroUsize,
    ) -> Batch<E> {
        {
            if self.pending.is_none() {
                self.total = include_total
                    .then(|| Group::new(&[], &[], exprs))
                    .transpose()?;
                if let Some(group) = &self.total {
                    self.payload.grow(group.bytes())?;
                }
                let mut groups = tuple_hash::Table::new(budget);
                while let Some(batch) = child(max)? {
                    for row in batch {
                        check()?;
                        let group = groups.get_or_insert::<E>(&row, layout, keys, || {
                            let group = Group::new(&row, keys, exprs)?;
                            let bytes = group.bytes();
                            Ok((group, bytes))
                        })?;
                        group.accumulate::<E>(&row, exprs, layout, eval, &mut self.payload)?;
                        if let Some(group) = &mut self.total {
                            group.accumulate::<E>(&row, exprs, layout, eval, &mut self.payload)?;
                        }
                    }
                }
                self.pending = Some(Box::new(groups.into_groups()));
            }
            let mut out = Vec::new();
            for group in self
                .pending
                .as_mut()
                .ok_or(Error::InvalidProgram)?
                .take(max.get())
            {
                check()?;
                out.push(group.finish(
                    &mut self.payload,
                    params,
                    eval,
                    keys,
                    exprs,
                    layout,
                    check,
                )?);
            }
            if out.len() < max.get() {
                if let Some(group) = self.total.take() {
                    out.push(group.finish(
                        &mut self.payload,
                        params,
                        eval,
                        &[],
                        exprs,
                        layout,
                        check,
                    )?);
                }
            }
            Ok((!out.is_empty()).then_some(out))
        }
    }
}

struct SingleKeys {
    pending: Option<Box<dyn Iterator<Item = Row> + Send>>,
}
impl SingleKeys {
    fn next<E: From<Error> + From<MemoryLimit>>(
        &mut self,
        child: &mut Pull<'_, E>,
        layout: &RowLayout,
        keys: &[SortKey],
        exprs: &[AggregateExpr],
        check: &dyn Fn() -> Result<(), E>,
        budget: &MemoryBudget,
        max: NonZeroUsize,
    ) -> Batch<E> {
        {
            if self.pending.is_none() {
                let mut groups = tuple_hash::Table::new(budget);
                while let Some(batch) = child(max)? {
                    for row in batch {
                        check()?;
                        groups.get_or_insert::<E>(&row, layout, keys, || {
                            let values = group_keys(&row, keys)?;
                            let bytes = row_bytes(&values);
                            Ok((values, bytes))
                        })?;
                    }
                }
                self.pending = Some(Box::new(groups.into_groups()));
            }
            let mut out = Vec::new();
            for key in self
                .pending
                .as_mut()
                .ok_or(Error::InvalidProgram)?
                .take(max.get())
            {
                check()?;
                let group = Group {
                    key,
                    states: std::iter::repeat_with(State::default)
                        .take(exprs.len())
                        .collect(),
                };
                out.push(group.emit(keys, exprs)?);
            }
            Ok((!out.is_empty()).then_some(out))
        }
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
        child: &mut Pull<'_, E>,
        sets: &[GroupingSet],
        exprs: &[AggregateExpr],
        check: &dyn Fn() -> Result<(), E>,
        max: NonZeroUsize,
    ) -> Batch<E> {
        let sets: Vec<_> = sets
            .iter()
            .filter(|s| s.key_count == 0)
            .chain(sets.iter().filter(|s| s.key_count != 0))
            .collect();
        {
            if !self.loaded {
                while let Some(batch) = child(max)? {
                    check()?;
                    for row in batch {
                        for (map, set) in self.groups.iter_mut().zip(&sets) {
                            if set.key_count == 0 {
                                continue;
                            }
                            let value = row.get(set.order[0].slot.0).ok_or(Error::MissingInput)?;
                            if let std::collections::hash_map::Entry::Vacant(entry) =
                                map.entry(value.as_i64().map_err(Error::from)?)
                            {
                                self.retained
                                    .grow(4 * size_of::<(Option<i64>, ScalarValue)>())?;
                                entry.insert(value.clone());
                            }
                        }
                    }
                }
                self.loaded = true;
            }
            let mut out = Vec::new();
            while self.set < sets.len() && out.len() < max.get() {
                check()?;
                if sets[self.set].key_count == 0 {
                    // An empty grouping set has exactly one group, even on
                    // empty input. No keys from another set can be forwarded.
                    let group = Group {
                        key: Vec::new(),
                        states: std::iter::repeat_with(State::default)
                            .take(exprs.len())
                            .collect(),
                    };
                    out.push(group.emit(&[], exprs)?);
                    self.set += 1;
                    continue;
                }
                let key = sets[self.set].order[0];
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
                while out.len() < max.get() {
                    let Some((_, value)) = self.pending.pop() else {
                        break;
                    };
                    let group = Group {
                        key: vec![value],
                        states: std::iter::repeat_with(State::default)
                            .take(exprs.len())
                            .collect(),
                    };
                    out.push(group.emit(&[key], exprs)?);
                }
                if self.pending.is_empty() {
                    self.set += 1;
                }
            }
            Ok((!out.is_empty()).then_some(out))
        }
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
        child: &mut Pull<'_, E>,
        sets: &[GroupingSet],
        layout: &RowLayout,
        exprs: &[AggregateExpr],
        params: &[ScalarValue],
        eval: physical_expr::EvalContext<'_>,
        check: &dyn Fn() -> Result<(), E>,
        max: NonZeroUsize,
    ) -> Batch<E> {
        {
            if !self.loaded {
                while let Some(batch) = child(max)? {
                    check()?;
                    for row in batch {
                        let row = SortRow::new(row, self.rows.len(), false)?;
                        self.retained
                            .grow(row.retained_bytes().saturating_add(size_of::<SortRow>()))?;
                        self.rows.push(row);
                    }
                }
                self.loaded = true;
            }
            let mut out = Vec::new();
            while self.set < sets.len() && out.len() < max.get() {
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
                    let mut group = Group::new(first, keys, exprs)?;
                    self.memory.resize(group.bytes())?;
                    while let Some(row) = self.rows.get(self.cursor) {
                        if self.cursor.is_multiple_of(1024) {
                            check()?;
                        }
                        let values = row.values()?;
                        if !same_group(&group.key, values, &bound[..keys.len()])? {
                            break;
                        }
                        group.accumulate::<E>(values, exprs, layout, eval, &mut self.memory)?;
                        self.cursor += 1;
                    }
                    out.push(group.finish(
                        &mut self.memory,
                        params,
                        eval,
                        keys,
                        exprs,
                        layout,
                        check,
                    )?);
                    self.memory.resize(0)?;
                }
                if self.cursor == self.rows.len() {
                    self.set += 1;
                    self.cursor = 0;
                }
            }
            Ok((!out.is_empty()).then_some(out))
        }
    }
}
