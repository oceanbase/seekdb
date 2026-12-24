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

use crate::operator::query::{Pull, Run};
use crate::operator::memory::{row_bytes, MemoryBudget, Reservation};
use crate::plan::{JoinMethod, JoinOutput};
use crate::operator::{ExecContext, MemoryLimit, ReadInterruption, Scan};
use crate::expression::{Error, InputSlot};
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
    size_of_val(rest.as_ref()) + std::iter::once(first).chain(rest.iter()).map(|v| match v {
        Component::Integer(_) | Component::NullField => 0,
        Component::Text(bytes) => bytes.len(),
    }).sum::<usize>()
}
type Entry = (Option<Key>, usize, Row);
type Slots = (InputSlot, InputSlot);

fn sort_input(rows: &mut [Entry], descending: bool) -> bool {
    let compare = |a: &Entry, b: &Entry| {
        let order = (a.0.is_none(), &a.0).cmp(&(b.0.is_none(), &b.0));
        if descending { order.reverse() } else { order }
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
    if let JoinMethod::RecordMerge { left: a, right: b, fields } = keys {
        let slot = if left { a } else { b };
        let value = row.get(slot.0).ok_or(Error::MissingInput)?;
        // A null record cannot match. Null fields in two present records
        // compare equal, and sort after non-null fields of the same type.
        if value.is_null() { return Ok(None); }
        let mut parts = crate::expression::record::expand(value, fields.clone())?.into_iter().map(|v| {
            Ok(v.as_i64()?.map_or(Component::NullField, Component::Integer))
        });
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
    let (JoinMethod::Merge { keys } | JoinMethod::MergeDescending { keys } | JoinMethod::MergeFromRight {keys} | JoinMethod::OrderedFull {keys,..}) = keys else {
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
fn constant_full<E>(
    outer: &mut Pull<'_, E>,
    mut next_inner: impl FnMut() -> Result<Option<Row>, E>,
    matches: bool,
    (left_width, right_width): (usize, usize),
    mut replay: Option<&mut crate::operator::MergeInputStats>,
    control: ExecContext<'_>,
    budget: &MemoryBudget,
    run: &mut Run<'_, E>,
) -> Result<(), E>
where E: From<Error> + From<MemoryLimit> + From<ReadInterruption> {
    let mut saved = budget.reserve();
    let mut group = Vec::new();
    while let Some(row) = next_inner()? {
        control.check()?;
        saved.grow(row_bytes(&row).saturating_add(size_of::<Row>()))?;
        group.push(row);
    }
    let mut current = budget.reserve();
    let mut left = None;
    let mut seen_left = false;
    let mut drain = !matches;
    let mut done = false;
    let mut cursor = 0;
    run(&mut |limit| {
        let mut batch = Vec::new();
        while batch.len() < limit.get() {
            control.check()?;
            if drain {
                if let Some(s) = &mut replay {
                    s.loops += u64::from(cursor == 0);
                    s.rows += u64::from(cursor < group.len());
                }
                if let Some(row) = group.get(cursor) {
                    let mut output = vec![ScalarValue::NULL; left_width];
                    output.extend_from_slice(row);
                    batch.push(output);
                    cursor += 1;
                    continue;
                }
                drain = false;
            }
            if done { break; }
            if left.is_none() {
                let Some(mut rows) = outer(NonZeroUsize::MIN)? else {
                    done = true;
                    drain = matches && !seen_left;
                    continue;
                };
                if rows.len() != 1 || rows[0].len() != left_width {
                    return Err(Error::InvalidRow.into());
                }
                if matches {
                    if let Some(s) = &mut replay { s.loops += 1; }
                }
                seen_left = true;
                current.resize(row_bytes(&rows[0]))?;
                left = rows.pop();
                cursor = 0;
            }
            let mut output = left.as_ref().ok_or(Error::InvalidRow)?.clone();
            if matches && !group.is_empty() {
                if let Some(s) = &mut replay { s.rows += 1; }
                output.extend_from_slice(&group[cursor]);
                cursor += 1;
            } else {
                output.resize(left_width + right_width, ScalarValue::NULL);
            }
            if !matches || cursor == group.len() {
                left = None;
                current.resize(0)?;
            }
            batch.push(output);
        }
        Ok((!batch.is_empty()).then_some(batch))
    })
}

/// Sort both inputs by integer or binary text key, preserving the input order of ties.
/// A repeated left key replays its matching right group. The shared
/// join loop applies residual predicates and null-extends unmatched rows.
pub(super) fn execute<E>(
    outer: &mut Pull<'_, E>,
    mut next_inner: impl FnMut() -> Result<Option<Row>, E>,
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
        let (Some(left), JoinOutput::PreserveLeft { null_width: right }) = (left_nulls, output) else {
            return Err(Error::InvalidProgram.into());
        };
        return constant_full(outer, next_inner, *matches, (left, right),
            samples.map(|s| &mut s[1]), control, budget, run);
    }
    let mut reserved = budget.reserve();
    let mut lhs = Vec::new();
    while let Some(rows) = outer(NonZeroUsize::new(64).unwrap())? {
        control.check()?;
        for row in rows {
            push::<E>(&mut lhs, keys, true, row, &mut reserved)?;
        }
    }
    if lhs.is_empty() && left_nulls.is_none() {
        return run(&mut |_| Ok(None));
    }
    let mut rhs = Vec::new();
    while let Some(row) = next_inner()? {
        control.check()?;
        push::<E>(&mut rhs, keys, false, row, &mut reserved)?;
    }
    if let JoinMethod::OrderedFull{descending,..}=keys {
        let (Some(width),JoinOutput::PreserveLeft{null_width})=(left_nulls,output) else {
            return Err(Error::InvalidRow.into());
        };
        reserved.grow(lhs.len())?;
        return preserve_right(&rhs,&lhs,null_width,JoinOutput::PreserveLeft{null_width:width},Some(descending),control,run,accept);
    }
    let descending = matches!(keys, JoinMethod::MergeDescending { .. });
    for (side, rows) in [&mut lhs, &mut rhs].into_iter().enumerate() {
        // A covering path can already supply the merge key in order.
        let sorted = sort_input(rows, descending);
        if let Some(inputs) = &mut samples {
            inputs[side] = crate::operator::MergeInputStats { loops: 1, rows: rows.len() as u64, sorts: u64::from(sorted) };
        }
        control.check()?;
    }
    if let JoinMethod::MergeFromRight {keys} = keys {
        let JoinOutput::PreserveLeft {null_width} = output else { return Err(Error::InvalidRow.into()) };
        if keys.len()!=1 || left_nulls.is_some() {return Err(Error::InvalidProgram.into());}
        reserved.grow(lhs.len())?;
        return preserve_right(&rhs,&lhs,null_width,JoinOutput::Matches,Some(&[false]),control,run,accept);
    }
    if let Some(width) = left_nulls {
        reserved.grow(rhs.len())?;
        return preserve_right(&lhs, &rhs, width, output, None, control, run, accept);
    }
    let mut sorted = lhs.into_iter();
    let mut group = 0..0;
    let mut previous = None;
    crate::operator::nested_loop::join_where(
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
                if previous != key {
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
                    previous = key;
                }
            }
            let group = if null { 0..0 } else { group.clone() };
            let mut matches = rhs[group.clone()].iter();
            Ok(Scan(move || {
                control.check()?;
                Ok(matches.next().map(|(_, _, row)| row.clone()))
            }))
        },
        budget,
        run,
        output,
        accept,
    )
}

// Keep a right group available until the last left peer has probed it.
// ON can reject individual pairs, so track matches per right tuple, not
// per key. Both cursors survive a batch boundary inside a duplicate run.
fn preserve_right<E>(
    left: &[Entry],
    right: &[Entry],
    left_width: usize,
    output: JoinOutput,
    reversed: Option<&[bool]>,
    control: ExecContext<'_>,
    run: &mut Run<'_, E>,
    mut accept: impl FnMut(&[ScalarValue]) -> Result<bool, E>,
) -> Result<(), E>
where
    E: From<Error> + From<ReadInterruption>,
{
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
    let mut seen = vec![false; right.len()];
    let (mut i, mut j, mut probe) = (0, 0, 0);
    let mut matched = false;
    run(&mut |limit| {
        let mut batch = Vec::new();
        while batch.len() < limit.get() {
            control.check()?;
            let order = match (left.get(i), right.get(j)) {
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
                if !seen[j] {
                    let mut row = vec![ScalarValue::NULL; left_width];
                    row.extend_from_slice(&right[j].2);
                    restore(&mut row);
                    batch.push(row);
                }
                j += 1;
                probe = j;
                continue;
            }
            if order == Ordering::Equal && right.get(probe).is_some_and(|r| r.0 == left[i].0) {
                let mut row = left[i].2.clone();
                row.extend_from_slice(&right[probe].2);
                restore(&mut row);
                if accept(&row)? {
                    matched = true;
                    seen[probe] = true;
                    batch.push(row);
                }
                probe += 1;
                continue;
            }
            if let Some(width) = right_width.filter(|_| !matched) {
                let mut row = left[i].2.clone();
                row.resize(row.len() + width, ScalarValue::NULL);
                restore(&mut row);
                batch.push(row);
            }
            i += 1;
            matched = false;
            probe = j;
        }
        Ok((!batch.is_empty()).then_some(batch))
    })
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
    let read = |row: &Row, key: InputSlot| -> Result<Option<i64>, Error> {
        Ok(row.get(key.0).ok_or(Error::MissingInput)?.as_i64()?)
    };
    let mut current = None;
    let mut exhausted = false;
    run(&mut |limit| {
        let mut rows = Vec::new();
        while rows.len() < limit.get() {
            control.check()?;
            let Some(row) = next()? else { break };
            if let Some(want) = read(&row, candidate)? {
                while !exhausted && current.is_none_or(|n| n < want) {
                    control.check()?;
                    let Some(mut batch) = exclusions(NonZeroUsize::MIN)? else {
                        exhausted = true;
                        break;
                    };
                    current = read(&batch.pop().ok_or(Error::InvalidRow)?, exclusion)?;
                }
                if current == Some(want) {
                    continue;
                }
            }
            rows.push(row);
        }
        Ok((!rows.is_empty()).then_some(rows))
    })
}
