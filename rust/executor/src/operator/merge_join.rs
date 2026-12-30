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

use crate::operator::memory::{row_bytes, MemoryBudget, Reservation};
use crate::operator::query::{Batch, Pull, Run};
use crate::operator::{BatchSource, ExecContext, MemoryLimit, ReadInterruption, Scan};
use physical_expr::{Error, InputSlot};
use physical_plan::{JoinMethod, JoinOutput};
use std::num::NonZeroUsize;
use values::ScalarValue;

type Row = Vec<ScalarValue>;
// Keep the frequent single integer key inline. A NULL in any
// component makes an equality key ineligible to match.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum Component {
    Integer(i64),
    Text(Box<[u8]>),
    NullField,
}

type Key = (Component, Box<[Component]>);

fn key_bytes((first, rest): &Key) -> usize {
    size_of_val(rest.as_ref())
        + std::iter::once(first)
            .chain(rest.iter())
            .map(|v| match v {
                Component::Integer(_) | Component::NullField => 0,
                Component::Text(bytes) => bytes.len(),
            })
            .sum::<usize>()
}
type Entry = (Option<Key>, usize, Row);
type Slots = (InputSlot, InputSlot);

fn sort_input(rows: &mut [Entry], descending: bool) -> bool {
    let compare = |a: &Entry, b: &Entry| {
        let order = (a.0.is_none(), &a.0).cmp(&(b.0.is_none(), &b.0));
        if descending {
            order.reverse()
        } else {
            order
        }
    };
    if rows.is_sorted_by(|a, b| !compare(a, b).is_gt()) {
        return false;
    }
    // Reverse only the key order. Ties always keep their input order.
    rows.sort_unstable_by(|a, b| compare(a, b).then_with(|| a.1.cmp(&b.1)));
    true
}

fn extract(row: &[ScalarValue], keys: &JoinMethod, left: bool) -> Result<Option<Key>, Error> {
    let field = |slot: &InputSlot| {
        let value = row.get(slot.0).ok_or(Error::MissingInput)?;
        match value.as_i64() {
            Ok(n) => Ok(n.map(Component::Integer)),
            Err(_) => value
                .as_bytes()
                .map(|s| s.map(|v| Component::Text(v.into())))
                .map_err(Error::from),
        }
    };
    if let JoinMethod::RecordMerge {
        left: a,
        right: b,
        fields,
    } = keys
    {
        let slot = if left { a } else { b };
        let value = row.get(slot.0).ok_or(Error::MissingInput)?;
        // A null record cannot match. Null fields in two present records
        // compare equal, and sort after non-null fields of the same type.
        if value.is_null() {
            return Ok(None);
        }
        let mut parts = physical_expr::record::expand(value, fields.clone())?
            .into_iter()
            .map(|v| Ok(v.as_i64()?.map_or(Component::NullField, Component::Integer)));
        let first = parts.next().ok_or(Error::MissingInput)??;
        return Ok(Some((first, parts.collect::<Result<Box<[_]>, Error>>()?)));
    }
    if let JoinMethod::MergeUsing {
        left: lhs,
        right: rhs,
    } = keys
    {
        for slot in if left { lhs } else { rhs } {
            if let Some(value) = field(slot)? {
                return Ok(Some((value, Box::new([]))));
            }
        }
        return Ok(None);
    }
    let (JoinMethod::Merge { keys }
    | JoinMethod::MergeDescending { keys }
    | JoinMethod::MergeFromRight { keys }
    | JoinMethod::OrderedFull { keys, .. }) = keys
    else {
        return Err(Error::InvalidRow);
    };
    let read = |(a, b): &Slots| field(if left { a } else { b });
    let (first, rest) = keys.split_first().ok_or(Error::MissingInput)?;
    let Some(head) = read(first)? else {
        return Ok(None);
    };
    let mut tail = Vec::with_capacity(rest.len());
    for key in rest {
        let Some(n) = read(key)? else { return Ok(None) };
        tail.push(n);
    }
    Ok(Some((head, tail.into_boxed_slice())))
}

fn push<E: From<Error> + From<MemoryLimit>>(
    rows: &mut Vec<Entry>,
    keys: &JoinMethod,
    left: bool,
    row: Row,
    reservation: &mut Reservation,
) -> Result<(), E> {
    let key = extract(&row, keys, left)?;
    if let Some(k) = &key {
        reservation.grow(key_bytes(k))?;
    }
    let previous = rows.capacity();
    rows.try_reserve(1).map_err(|_| MemoryLimit)?;
    reservation.grow((rows.capacity() - previous) * size_of::<Entry>())?;
    reservation.grow(row_bytes(&row))?;
    rows.push((key, rows.len(), row));
    Ok(())
}

/// With no merge clauses all right tuples belong to a single replayable
/// group. A false qualification drains that group before the unmatched
/// left tuples, avoiding a quadratic search and per-tuple match flags.
pub(super) struct ConstantFull {
    group: Vec<Row>,
    _saved: Reservation,
    current: Reservation,
    left: Option<Row>,
    seen_left: bool,
    drain: bool,
    done: bool,
    cursor: usize,
}

impl ConstantFull {
    pub(super) fn build<E>(
        mut next_inner: impl FnMut() -> Result<Option<Row>, E>,
        matches: bool,
        control: ExecContext<'_>,
        budget: &MemoryBudget,
    ) -> Result<Self, E>
    where
        E: From<MemoryLimit> + From<ReadInterruption>,
    {
        let mut saved = budget.reserve();
        let mut group = Vec::new();
        while let Some(row) = next_inner()? {
            control.check()?;
            saved.grow(row_bytes(&row).saturating_add(size_of::<Row>()))?;
            group.push(row);
        }
        Ok(Self {
            group,
            _saved: saved,
            current: budget.reserve(),
            left: None,
            seen_left: false,
            drain: !matches,
            done: false,
            cursor: 0,
        })
    }

    pub(super) fn next<E>(
        &mut self,
        outer: &mut Pull<'_, E>,
        matches: bool,
        (left_width, right_width): (usize, usize),
        mut replay: Option<&mut crate::operator::MergeInputStats>,
        control: ExecContext<'_>,
        limit: NonZeroUsize,
    ) -> crate::operator::query::Batch<E>
    where
        E: From<Error> + From<MemoryLimit> + From<ReadInterruption>,
    {
        let mut batch = Vec::new();
        while batch.len() < limit.get() {
            control.check()?;
            if self.drain {
                if let Some(s) = &mut replay {
                    s.loops += u64::from(self.cursor == 0);
                    s.rows += u64::from(self.cursor < self.group.len());
                }
                if let Some(row) = self.group.get(self.cursor) {
                    let mut output = vec![ScalarValue::NULL; left_width];
                    output.extend_from_slice(row);
                    batch.push(output);
                    self.cursor += 1;
                    continue;
                }
                self.drain = false;
            }
            if self.done {
                break;
            }
            if self.left.is_none() {
                let Some(mut rows) = outer(NonZeroUsize::MIN)? else {
                    self.done = true;
                    self.drain = matches && !self.seen_left;
                    continue;
                };
                if rows.len() != 1 || rows[0].len() != left_width {
                    return Err(Error::InvalidRow.into());
                }
                if matches {
                    if let Some(s) = &mut replay {
                        s.loops += 1;
                    }
                }
                self.seen_left = true;
                self.current.resize(row_bytes(&rows[0]))?;
                self.left = rows.pop();
                self.cursor = 0;
            }
            let mut output = self.left.as_ref().ok_or(Error::InvalidRow)?.clone();
            if matches && !self.group.is_empty() {
                if let Some(s) = &mut replay {
                    s.rows += 1;
                }
                output.extend_from_slice(&self.group[self.cursor]);
                self.cursor += 1;
            } else {
                output.resize(left_width + right_width, ScalarValue::NULL);
            }
            if !matches || self.cursor == self.group.len() {
                self.left = None;
                self.current.resize(0)?;
            }
            batch.push(output);
        }
        Ok((!batch.is_empty()).then_some(batch))
    }
}

/// Sort both inputs by integer or binary text key, preserving the input order of ties.
/// A repeated left key replays its matching right group. The shared
/// join loop applies residual predicates and null-extends unmatched rows.
pub(super) fn execute<E>(
    outer: &mut Pull<'_, E>,
    next_inner: impl FnMut() -> Result<Option<Row>, E>,
    keys: &JoinMethod,
    mut samples: Option<&mut [crate::operator::MergeInputStats; 2]>,
    control: ExecContext<'_>,
    budget: &MemoryBudget,
    run: &mut Run<'_, E>,
    output: JoinOutput,
    left_nulls: Option<usize>,
    accept: impl FnMut(&[ScalarValue]) -> Result<bool, E>,
) -> Result<(), E>
where
    E: From<Error> + From<MemoryLimit> + From<ReadInterruption>,
{
    if let JoinMethod::ConstantFull { matches } = keys {
        let (Some(left), JoinOutput::PreserveLeft { null_width: right }) = (left_nulls, output)
        else {
            return Err(Error::InvalidProgram.into());
        };
        let mut join = ConstantFull::build(next_inner, *matches, control, budget)?;
        return run(&mut |limit| {
            join.next(
                outer,
                *matches,
                (left, right),
                samples.as_deref_mut().map(|s| &mut s[1]),
                control,
                limit,
            )
        });
    }

    let mut state = Merge::build(
        outer, next_inner, keys, samples, control, budget, output, left_nulls,
    )?;
    let mut accept = accept;
    run(&mut |limit| state.next(keys, control, output, &mut accept, limit))
}

pub(super) struct Merge(Inputs);

enum Inputs {
    Empty,
    Matches {
        sorted: std::vec::IntoIter<Entry>,
        rhs: Vec<Entry>,
        group: std::ops::Range<usize>,
        previous: Option<Key>,
        reserved: Reservation,
        active: crate::operator::nested_loop::JoinState<std::ops::Range<usize>>,
    },
    Preserved(Preserved),
}

impl Merge {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn build<E>(
        outer: &mut Pull<'_, E>,
        mut next_inner: impl FnMut() -> Result<Option<Row>, E>,
        keys: &JoinMethod,
        mut samples: Option<&mut [crate::operator::MergeInputStats; 2]>,
        control: ExecContext<'_>,
        budget: &MemoryBudget,
        output: JoinOutput,
        left_nulls: Option<usize>,
    ) -> Result<Self, E>
    where
        E: From<Error> + From<MemoryLimit> + From<ReadInterruption>,
    {
        let mut reserved = budget.reserve();
        let mut lhs = Vec::new();
        while let Some(rows) = outer(NonZeroUsize::new(64).unwrap())? {
            control.check()?;
            for row in rows {
                push::<E>(&mut lhs, keys, true, row, &mut reserved)?;
            }
        }
        if lhs.is_empty() && left_nulls.is_none() {
            return Ok(Self(Inputs::Empty));
        }
        let mut rhs = Vec::new();
        while let Some(row) = next_inner()? {
            control.check()?;
            push::<E>(&mut rhs, keys, false, row, &mut reserved)?;
        }
        if let JoinMethod::OrderedFull { .. } = keys {
            let (Some(width), JoinOutput::PreserveLeft { null_width }) = (left_nulls, output)
            else {
                return Err(Error::InvalidRow.into());
            };
            reserved.grow(lhs.len())?;
            return Ok(Self::preserve(
                rhs,
                lhs,
                null_width,
                JoinOutput::PreserveLeft { null_width: width },
                reserved,
            ));
        }
        let descending = matches!(keys, JoinMethod::MergeDescending { .. });
        for (side, rows) in [&mut lhs, &mut rhs].into_iter().enumerate() {
            // A covering path can already supply the merge key in order.
            let sorted = sort_input(rows, descending);
            if let Some(inputs) = &mut samples {
                inputs[side] = crate::operator::MergeInputStats {
                    loops: 1,
                    rows: rows.len() as u64,
                    sorts: u64::from(sorted),
                };
            }
            control.check()?;
        }
        if let JoinMethod::MergeFromRight { keys } = keys {
            let JoinOutput::PreserveLeft { null_width } = output else {
                return Err(Error::InvalidRow.into());
            };
            if keys.len() != 1 || left_nulls.is_some() {
                return Err(Error::InvalidProgram.into());
            }
            reserved.grow(lhs.len())?;
            return Ok(Self::preserve(
                rhs,
                lhs,
                null_width,
                JoinOutput::Matches,
                reserved,
            ));
        }
        if let Some(width) = left_nulls {
            reserved.grow(rhs.len())?;
            return Ok(Self::preserve(lhs, rhs, width, output, reserved));
        }

        Ok(Self(Inputs::Matches {
            sorted: lhs.into_iter(),
            rhs,
            group: 0..0,
            previous: None,
            reserved,
            active: crate::operator::nested_loop::JoinState::new(budget),
        }))
    }

    fn preserve(
        left: Vec<Entry>,
        right: Vec<Entry>,
        left_width: usize,
        output: JoinOutput,
        reserved: Reservation,
    ) -> Self {
        Self(Inputs::Preserved(Preserved {
            seen: vec![false; right.len()],
            left,
            right,
            left_width,
            output,
            left_pos: 0,
            right_pos: 0,
            probe: 0,
            matched: false,
            _reserved: reserved,
        }))
    }

    pub(super) fn next<E>(
        &mut self,
        keys: &JoinMethod,
        control: ExecContext<'_>,
        output: JoinOutput,
        accept: impl FnMut(&[ScalarValue]) -> Result<bool, E>,
        limit: NonZeroUsize,
    ) -> Batch<E>
    where
        E: From<Error> + From<MemoryLimit> + From<ReadInterruption>,
    {
        match &mut self.0 {
            Inputs::Empty => Ok(None),
            Inputs::Preserved(state) => state.next(keys, control, accept, limit),
            Inputs::Matches {
                sorted,
                rhs,
                group,
                previous,
                reserved,
                active,
            } => {
                let descending = matches!(keys, JoinMethod::MergeDescending { .. });
                active.pull_with(
                    &mut |_| {
                        control.check()?;
                        Ok(sorted.next().map(|(key, _, row)| {
                            if let Some(k) = &key {
                                reserved.release(key_bytes(k));
                            }
                            reserved.release(row_bytes(&row));
                            vec![row]
                        }))
                    },
                    None,
                    None,
                    |row, _| {
                        let key = extract(row, keys, true)?;
                        let null = key.is_none();
                        if let Some(value) = &key {
                            if *previous != key {
                                while group.end < rhs.len()
                                    && match &rhs[group.end].0 {
                                        None => descending,
                                        Some(k) if descending => k > value,
                                        Some(k) => k < value,
                                    }
                                {
                                    group.end += 1;
                                }
                                group.start = group.end;
                                while group.end < rhs.len() && rhs[group.end].0 == key {
                                    group.end += 1;
                                }
                                *previous = key;
                            }
                        }
                        Ok(if null { 0..0 } else { group.clone() })
                    },
                    |range, _, max| {
                        Scan(|| {
                            control.check()?;
                            Ok::<_, E>(range.next().map(|index| rhs[index].2.clone()))
                        })
                        .next_batch(max)
                    },
                    output,
                    accept,
                    limit,
                )
            }
        }
    }
}

// Keep a right group available until the last left peer has probed it.
// ON can reject individual pairs, so track matches per right tuple, not
// per key. Both cursors survive a batch boundary inside a duplicate run.
struct Preserved {
    left: Vec<Entry>,
    right: Vec<Entry>,
    left_width: usize,
    output: JoinOutput,
    seen: Vec<bool>,
    left_pos: usize,
    right_pos: usize,
    probe: usize,
    matched: bool,
    _reserved: Reservation,
}

impl Preserved {
    fn next<E>(
        &mut self,
        keys: &JoinMethod,
        control: ExecContext<'_>,
        mut accept: impl FnMut(&[ScalarValue]) -> Result<bool, E>,
        limit: NonZeroUsize,
    ) -> Batch<E>
    where
        E: From<Error> + From<ReadInterruption>,
    {
        let (left, right, left_width, output) =
            (&self.left, &self.right, self.left_width, self.output);
        let reversed = match keys {
            JoinMethod::OrderedFull { descending, .. } => Some(descending.as_slice()),
            JoinMethod::MergeFromRight { .. } => Some(&[false][..]),
            _ => None,
        };
        use std::cmp::Ordering;
        let right_width = match output {
            JoinOutput::PreserveLeft { null_width } => Some(null_width),
            JoinOutput::Matches => None,
            _ => return Err(Error::InvalidRow.into()),
        };
        // Physical order may be the reverse of the SQL column order.
        let restore = |row: &mut Row| {
            if reversed.is_some() {
                row.rotate_left(left_width);
            }
        };
        let mut batch = Vec::new();
        while batch.len() < limit.get() {
            control.check()?;
            let order = match (left.get(self.left_pos), right.get(self.right_pos)) {
                (None, None) => break,
                (None, _) => Ordering::Greater,
                (_, None) => Ordering::Less,
                (Some((Some(a), ..)), Some((Some(b), ..))) => {
                    if let Some(directions) = reversed {
                        fn components(k: &Key) -> impl Iterator<Item = &Component> {
                            std::iter::once(&k.0).chain(k.1.iter())
                        }
                        components(a)
                            .zip(components(b))
                            .zip(directions)
                            .find_map(|((x, y), desc)| {
                                let order = if *desc { y.cmp(x) } else { x.cmp(y) };
                                (order != Ordering::Equal).then_some(order)
                            })
                            .unwrap_or(Ordering::Equal)
                    } else {
                        a.cmp(b)
                    }
                }
                // With presorted composite inputs a NULL can occur in any
                // position. Emit the unmatchable driver before advancing.
                (Some((None, ..)), _) if reversed.is_some() => Ordering::Less,
                (_, Some((None, ..))) if reversed.is_some() => Ordering::Greater,
                // NULLs sort last and never form an equality group.
                (_, Some((None, ..))) => Ordering::Less,
                _ => Ordering::Greater,
            };
            if order == Ordering::Greater {
                if !self.seen[self.right_pos] {
                    let mut row = vec![ScalarValue::NULL; left_width];
                    row.extend_from_slice(&right[self.right_pos].2);
                    restore(&mut row);
                    batch.push(row);
                }
                self.right_pos += 1;
                self.probe = self.right_pos;
                continue;
            }
            if order == Ordering::Equal
                && right
                    .get(self.probe)
                    .is_some_and(|r| r.0 == left[self.left_pos].0)
            {
                let mut row = left[self.left_pos].2.clone();
                row.extend_from_slice(&right[self.probe].2);
                restore(&mut row);
                if accept(&row)? {
                    self.matched = true;
                    self.seen[self.probe] = true;
                    batch.push(row);
                }
                self.probe += 1;
                continue;
            }
            if let Some(width) = right_width.filter(|_| !self.matched) {
                let mut row = left[self.left_pos].2.clone();
                row.resize(row.len() + width, ScalarValue::NULL);
                restore(&mut row);
                batch.push(row);
            }
            self.left_pos += 1;
            self.matched = false;
            self.probe = self.right_pos;
        }
        Ok((!batch.is_empty()).then_some(batch))
    }
}

/// Compare sorted candidates with a monotone stream of exclusion keys.
/// Keep the first key >= the candidate across calls so both sides can
/// contain duplicates. A null candidate never satisfies strict equality.
pub(super) fn right_anti<E>(
    exclusions: &mut Pull<'_, E>,
    mut next: impl FnMut() -> Result<Option<Row>, E>,
    exclusion: InputSlot,
    candidate: InputSlot,
    control: ExecContext<'_>,
    run: &mut Run<'_, E>,
) -> Result<(), E>
where
    E: From<Error> + From<ReadInterruption>,
{
    let mut state = RightAnti::default();
    run(&mut |limit| state.next(exclusions, &mut next, exclusion, candidate, control, limit))
}

#[derive(Default)]
pub(super) struct RightAnti {
    current: Option<i64>,
    exhausted: bool,
}

impl RightAnti {
    pub(super) fn next<E>(
        &mut self,
        exclusions: &mut Pull<'_, E>,
        mut next: impl FnMut() -> Result<Option<Row>, E>,
        exclusion: InputSlot,
        candidate: InputSlot,
        control: ExecContext<'_>,
        limit: NonZeroUsize,
    ) -> Batch<E>
    where
        E: From<Error> + From<ReadInterruption>,
    {
        let read = |row: &Row, key: InputSlot| -> Result<Option<i64>, Error> {
            Ok(row.get(key.0).ok_or(Error::MissingInput)?.as_i64()?)
        };
        let mut rows = Vec::new();
        while rows.len() < limit.get() {
            control.check()?;
            let Some(row) = next()? else { break };
            if let Some(want) = read(&row, candidate)? {
                while !self.exhausted && self.current.is_none_or(|n| n < want) {
                    control.check()?;
                    let Some(mut batch) = exclusions(NonZeroUsize::MIN)? else {
                        self.exhausted = true;
                        break;
                    };
                    self.current = read(&batch.pop().ok_or(Error::InvalidRow)?, exclusion)?;
                }
                if self.current == Some(want) {
                    continue;
                }
            }
            rows.push(row);
        }
        Ok((!rows.is_empty()).then_some(rows))
    }
}
