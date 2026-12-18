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
type Entry = (Option<i64>, usize, Row);

fn push<E: From<Error> + From<MemoryLimit>>(
    rows: &mut Vec<Entry>,
    slot: InputSlot,
    row: Row,
    reservation: &mut Reservation<'_>,
) -> Result<(), E> {
    let key = row
        .get(slot.0)
        .ok_or(Error::MissingInput)?
        .as_i64()
        .map_err(Error::from)?;
    let previous = rows.capacity();
    rows.try_reserve(1).map_err(|_| MemoryLimit)?;
    reservation.grow((rows.capacity() - previous) * size_of::<Entry>())?;
    reservation.grow(row_bytes(&row))?;
    rows.push((key, rows.len(), row));
    Ok(())
}

/// Sort both inputs by signed key, preserving the input order of ties.
/// A repeated left key replays its matching right group. The shared
/// join loop applies residual predicates and null-extends unmatched rows.
pub(super) fn execute<E>(
    outer: &mut Pull<'_, E>,
    mut next_inner: impl FnMut() -> Result<Option<Row>, E>,
    (left, right): (InputSlot, InputSlot),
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
            push::<E>(&mut lhs, left, row, &mut reserved)?;
        }
    }
    if lhs.is_empty() {
        return run(&mut |_| Ok(None));
    }
    let mut rhs = Vec::new();
    while let Some(row) = next_inner()? {
        control.check()?;
        push::<E>(&mut rhs, right, row, &mut reserved)?;
    }
    for rows in [&mut lhs, &mut rhs] {
        rows.sort_unstable_by_key(|(key, pos, _)| (key.is_none(), *key, *pos));
        control.check()?;
    }
    let mut sorted = lhs.into_iter();
    let mut group = 0..0;
    let mut previous = None;
    crate::nested_loop::join_where(
        &mut |_| {
            control.check()?;
            Ok(sorted.next().map(|(_, _, row)| {
                reserved.release(row_bytes(&row));
                vec![row]
            }))
        },
        Some(left),
        |_, key| {
            let key = key
                .ok_or(Error::MissingInput)?
                .as_i64()
                .map_err(Error::from)?;
            if previous != key {
                while group.end < rhs.len() && rhs[group.end].0.is_some_and(|k| Some(k) < key) {
                    group.end += 1;
                }
                group.start = group.end;
                while group.end < rhs.len() && rhs[group.end].0 == key {
                    group.end += 1;
                }
                previous = key;
            }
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
