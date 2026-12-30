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
use crate::operator::query::columnar::{ChunkCursor, Columns};
use crate::operator::query::ColumnPull;
use crate::operator::{ExecContext, MemoryLimit, ReadInterruption};
use physical_expr::{Error, InputSlot};
use physical_plan::{JoinMethod, JoinOutput};
use sql_types::RowLayout;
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
    outer: ChunkCursor,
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
            saved.reserve_slot(&mut group)?;
            saved.grow(row_bytes(&row))?;
            group.push(row);
        }
        Ok(Self {
            outer: ChunkCursor::default(),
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
        outer: &mut ColumnPull<'_, E>,
        layout: &RowLayout,
        matches: bool,
        (left_width, right_width): (usize, usize),
        mut replay: Option<&mut crate::operator::MergeInputStats>,
        control: ExecContext<'_>,
        limit: NonZeroUsize,
        columns: &mut Columns<'_>,
    ) -> Result<(), E>
    where
        E: From<Error> + From<MemoryLimit> + From<ReadInterruption>,
    {
        let mut pair = Vec::new();
        while columns.len() < limit.get() {
            pair.clear();
            control.check()?;
            if self.drain {
                if let Some(s) = &mut replay {
                    s.loops += u64::from(self.cursor == 0);
                    s.rows += u64::from(self.cursor < self.group.len());
                }
                if let Some(row) = self.group.get(self.cursor) {
                    pair.resize(left_width, ScalarValue::NULL);
                    pair.extend_from_slice(row);
                    self.cursor += 1;
                    if !columns.append(&pair)? {
                        break;
                    }
                    continue;
                }
                self.drain = false;
            }
            if self.done {
                break;
            }
            if self.left.is_none() {
                let Some(row) = self.outer.next(outer, layout, NonZeroUsize::MIN)? else {
                    self.done = true;
                    self.drain = matches && !self.seen_left;
                    continue;
                };
                if row.len() != left_width {
                    return Err(Error::InvalidRow.into());
                }
                if matches {
                    if let Some(s) = &mut replay {
                        s.loops += 1;
                    }
                }
                self.seen_left = true;
                self.current.resize(row_bytes(&row))?;
                self.left = Some(row);
                self.cursor = 0;
            }
            pair.extend_from_slice(self.left.as_ref().ok_or(Error::InvalidRow)?);
            if matches && !self.group.is_empty() {
                if let Some(s) = &mut replay {
                    s.rows += 1;
                }
                pair.extend_from_slice(&self.group[self.cursor]);
                self.cursor += 1;
            } else {
                pair.resize(left_width + right_width, ScalarValue::NULL);
            }
            let more = columns.append(&pair)?;
            if !matches || self.cursor == self.group.len() {
                pair.clear();
                self.left = None;
                self.current.resize(0)?;
            }
            if !more {
                break;
            }
        }
        Ok(())
    }
}

/// Sort both inputs by integer or binary text key, preserving the input order of ties.
/// A repeated left key replays its matching right group. The shared
/// join loop applies residual predicates and null-extends unmatched rows.
pub(super) struct Merge(Inputs);

enum Inputs {
    Empty,
    Matches {
        sorted: std::vec::IntoIter<Entry>,
        rhs: Vec<Entry>,
        group: std::ops::Range<usize>,
        active: crate::operator::nested_loop::Probe<std::ops::Range<usize>>,
    },
    Preserved(Preserved),
}

impl Merge {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn build<E>(
        outer: &mut ColumnPull<'_, E>,
        layout: &RowLayout,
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
        let mut input = ChunkCursor::default();
        while let Some(row) = input.next(outer, layout, NonZeroUsize::new(64).unwrap())? {
            control.check()?;
            push::<E>(&mut lhs, keys, true, row, &mut reserved)?;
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
            active: crate::operator::nested_loop::Probe::new(reserved),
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
        columns: &mut Columns<'_>,
    ) -> Result<(), E>
    where
        E: From<Error> + From<MemoryLimit> + From<ReadInterruption>,
    {
        match &mut self.0 {
            Inputs::Empty => Ok(()),
            Inputs::Preserved(state) => state.next(keys, control, accept, limit, columns),
            Inputs::Matches {
                sorted,
                rhs,
                group,
                active,
            } => {
                let descending = matches!(keys, JoinMethod::MergeDescending { .. });
                active.pull(
                    |reserved| {
                        control.check()?;
                        let Some((key, _, row)) = sorted.next() else {
                            return Ok(None);
                        };
                        let Some(key) = key else {
                            return Ok(Some((row, None)));
                        };
                        let range = matching_group(rhs, group, &key, descending);
                        reserved.release(key_bytes(&key));
                        Ok(Some((row, Some(range))))
                    },
                    None,
                    |range, _| {
                        control.check()?;
                        Ok(range.next().map(|index| rhs[index].2.iter().cloned()))
                    },
                    output,
                    accept,
                    limit,
                    columns,
                )
            }
        }
    }
}

// The left input is monotone. Only repeated keys can reuse a group.
fn matching_group(
    rhs: &[Entry],
    group: &mut std::ops::Range<usize>,
    key: &Key,
    descending: bool,
) -> std::ops::Range<usize> {
    if group.start < group.end && rhs[group.start].0.as_ref() == Some(key) {
        return group.clone();
    }
    while group.end < rhs.len()
        && match &rhs[group.end].0 {
            None => descending,
            Some(other) if descending => other > key,
            Some(other) => other < key,
        }
    {
        group.end += 1;
    }
    group.start = group.end;
    while group.end < rhs.len() && rhs[group.end].0.as_ref() == Some(key) {
        group.end += 1;
    }
    group.clone()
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
        columns: &mut Columns<'_>,
    ) -> Result<(), E>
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
        let mut pair = Vec::new();
        while columns.len() < limit.get() {
            pair.clear();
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
                let index = self.right_pos;
                self.right_pos += 1;
                self.probe = self.right_pos;
                if !self.seen[index] {
                    pair.resize(left_width, ScalarValue::NULL);
                    pair.extend_from_slice(&right[index].2);
                    restore(&mut pair);
                    if !columns.append(&pair)? {
                        break;
                    }
                }
                continue;
            }
            if order == Ordering::Equal
                && right
                    .get(self.probe)
                    .is_some_and(|r| r.0 == left[self.left_pos].0)
            {
                let index = self.probe;
                self.probe += 1;
                pair.extend_from_slice(&left[self.left_pos].2);
                pair.extend_from_slice(&right[index].2);
                restore(&mut pair);
                if accept(&pair)? {
                    self.matched = true;
                    self.seen[index] = true;
                    if !columns.append(&pair)? {
                        break;
                    }
                }
                continue;
            }
            let index = self.left_pos;
            let padding = right_width.filter(|_| !self.matched);
            self.left_pos += 1;
            self.matched = false;
            self.probe = self.right_pos;
            if let Some(width) = padding {
                pair.extend_from_slice(&left[index].2);
                pair.resize(pair.len() + width, ScalarValue::NULL);
                restore(&mut pair);
                if !columns.append(&pair)? {
                    break;
                }
            }
        }
        Ok(())
    }
}

/// Compare sorted candidates with a monotone stream of exclusion keys.
/// Keep the first key >= the candidate across calls so both sides can
/// contain duplicates. A null candidate never satisfies strict equality.
#[derive(Default)]
pub(super) struct RightAnti {
    input: ChunkCursor,
    current: Option<i64>,
    exhausted: bool,
}

impl RightAnti {
    pub(super) fn next<E>(
        &mut self,
        exclusions: &mut ColumnPull<'_, E>,
        layout: &RowLayout,
        mut next: impl FnMut() -> Result<Option<Row>, E>,
        exclusion: InputSlot,
        candidate: InputSlot,
        control: ExecContext<'_>,
        limit: NonZeroUsize,
        columns: &mut Columns<'_>,
    ) -> Result<(), E>
    where
        E: From<Error> + From<ReadInterruption>,
    {
        while columns.len() < limit.get() {
            control.check()?;
            let Some(row) = next()? else { break };
            let key = row.get(candidate.0).ok_or(Error::MissingInput)?;
            if let Some(want) = key.as_i64().map_err(Error::from)? {
                while !self.exhausted && self.current.is_none_or(|n| n < want) {
                    control.check()?;
                    let Some(value) = self.input.next_value(
                        exclusions,
                        layout,
                        NonZeroUsize::MIN,
                        exclusion.0,
                    )?
                    else {
                        self.exhausted = true;
                        break;
                    };
                    self.current = value.as_i64().map_err(Error::from)?;
                }
                if self.current == Some(want) {
                    continue;
                }
            }
            if !columns.append(&row)? {
                break;
            }
        }
        Ok(())
    }
}
