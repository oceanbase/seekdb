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

use crate::execute::{Pull, Run};
use crate::memory::{row_bytes, MemoryBudget, Reservation};
use crate::plan::JoinOutput;
use crate::{ExecContext, MemoryLimit, ReadInterruption, Scan};
use scalar::{Error, InputSlot};
use std::num::NonZeroUsize;
use values::ScalarValue;

type Row = Vec<ScalarValue>;
// Keep the frequent single integer key inline. A NULL in any
// component makes an equality key ineligible to match.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum Component {
    Integer(i64),
    Text(Box<[u8]>),
}

type Key = (Component, Box<[Component]>);

fn key_bytes((first, rest): &Key) -> usize {
    size_of_val(rest.as_ref()) + std::iter::once(first).chain(rest.iter()).map(|v| match v {
        Component::Integer(_) => 0,
        Component::Text(bytes) => bytes.len(),
    }).sum::<usize>()
}
type Entry = (Option<Key>, usize, Row);
type Slots = (InputSlot, InputSlot);

fn extract(row: &[ScalarValue], keys: &[Slots], left: bool) -> Result<Option<Key>, Error> {
    let read = |(a, b): &Slots| {
        let slot = if left { a } else { b };
        let value = row.get(slot.0).ok_or(Error::MissingInput)?;
        match value.as_i64() {
            Ok(n) => Ok(n.map(Component::Integer)),
            Err(_) => value.as_bytes().map(|s| s.map(|v| Component::Text(v.into()))).map_err(Error::from),
        }
    };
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
    keys: &[Slots],
    left: bool,
    row: Row,
    reservation: &mut Reservation<'_>,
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

/// Sort both inputs by integer or binary text key, preserving the input order of ties.
/// A repeated left key replays its matching right group. The shared
/// join loop applies residual predicates and null-extends unmatched rows.
pub(super) fn execute<E>(
    outer: &mut Pull<'_, E>,
    mut next_inner: impl FnMut() -> Result<Option<Row>, E>,
    keys: &[Slots],
    control: ExecContext<'_>,
    budget: &MemoryBudget,
    run: &mut Run<'_, E>,
    output: JoinOutput,
    accept: impl FnMut(&[ScalarValue]) -> Result<bool, E>,
) -> Result<(), E>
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
    if lhs.is_empty() {
        return run(&mut |_| Ok(None));
    }
    let mut rhs = Vec::new();
    while let Some(row) = next_inner()? {
        control.check()?;
        push::<E>(&mut rhs, keys, false, row, &mut reserved)?;
    }
    for rows in [&mut lhs, &mut rhs] {
        // A covering path can already supply the merge key in order.
        if !rows.is_sorted_by(|a,b| (a.0.is_none(), &a.0) <= (b.0.is_none(), &b.0)) {
            rows.sort_unstable_by(|a, b| (a.0.is_none(), &a.0, a.1).cmp(&(b.0.is_none(), &b.0, b.1)));
        }
        control.check()?;
    }
    let mut sorted = lhs.into_iter();
    let mut group = 0..0;
    let mut previous = None;
    crate::nested_loop::join_where(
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
        |row, _| {
            let key = extract(row, keys, true)?;
            let null = key.is_none();
            if let Some(value) = &key {
                if previous != key {
                    while group.end < rhs.len()
                        && rhs[group.end].0.as_ref().is_some_and(|k| k < value)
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
