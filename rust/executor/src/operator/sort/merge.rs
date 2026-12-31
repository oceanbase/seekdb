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

//! Ordered inputs keep their current batch until its last winner is emitted.
//! A comparison borrows only key fields. The losing payload stays in its column.
use super::{compare_key, compare_values, Check, SortRow};
use crate::operator::memory::{MemoryBudget, Reservation};
use crate::operator::query::{columnar::Columns, PullResult};
use crate::operator::MemoryLimit;
use column_batch::DataChunk;
use physical_expr::Error;
use physical_plan::BoundSortKey;
use sql_types::{Oid, RowLayout, SqlType};
use std::{cmp::Ordering, num::NonZeroUsize};
use values::{ScalarValue, ScalarValueView};

/// Top-N compares one input position with its retained heap root. Merge
/// compares two positions, potentially from different branch layouts.
#[derive(Clone, Copy)]
pub(in crate::operator) enum SortEntry<'a> {
    Input(&'a DataChunk, &'a RowLayout, usize),
    Stored(&'a SortRow),
}

impl<'a> SortEntry<'a> {
    pub(in crate::operator) fn value(self, slot: usize) -> Result<ScalarValue, Error> {
        match self {
            Self::Input(batch, layout, position) => Ok(batch.value(layout, position, slot)?),
            Self::Stored(row) => match row.key_columns() {
                Some(values) => values.get(slot).cloned().ok_or(Error::InvalidRow),
                None => Ok(row
                    .signed_values()
                    .and_then(|values| values.get(slot))
                    .ok_or(Error::InvalidRow)?
                    .map_or(ScalarValue::NULL, ScalarValue::bigint)),
            },
        }
    }

    fn bytes(self, slot: usize, declaration: &'a SqlType) -> Result<ScalarValueView<'a>, Error> {
        match self {
            Self::Input(batch, layout, position) => {
                let source = &layout.column(slot).ok_or(Error::InvalidRow)?.sql_type;
                let vector = batch.columns().get(slot).ok_or(Error::InvalidRow)?;
                Ok(match vector.bytes(source, position)? {
                    Some(bytes) => ScalarValueView::try_bytes(declaration.base_type(), bytes)?,
                    None => ScalarValueView::Null(declaration),
                })
            }
            Self::Stored(row) => row.get(slot, declaration),
        }
    }

    pub(in crate::operator) fn compare(
        self,
        other: SortEntry<'_>,
        keys: &[BoundSortKey<'_>],
    ) -> Result<Ordering, Error> {
        for bound in keys {
            let BoundSortKey {
                key, declaration, ..
            } = *bound;
            let slot = key.slot.0;
            let order = match declaration.builtin() {
                Some(Oid::TEXT | Oid::VARCHAR | Oid::BYTEA) => compare_key(
                    self.bytes(slot, declaration)?,
                    other.bytes(slot, declaration)?,
                    key,
                    declaration,
                )?,
                _ => compare_values(&self.value(slot)?, &other.value(slot)?, bound)?,
            };
            if !order.is_eq() {
                return Ok(order);
            }
        }
        Ok(Ordering::Equal)
    }
}

pub(in crate::operator) struct MergeInput {
    pub(in crate::operator) batch: DataChunk,
    pub(in crate::operator) offset: usize,
    held: Reservation,
}

impl MergeInput {
    pub(in crate::operator) fn new(memory: &MemoryBudget) -> Self {
        Self {
            batch: DataChunk::default(),
            offset: 0,
            held: memory.reserve(),
        }
    }

    pub(in crate::operator) fn loaded<E: From<Error> + From<MemoryLimit>>(
        &mut self,
        max: NonZeroUsize,
    ) -> Result<(), E> {
        if !(1..=max.get()).contains(&self.batch.logical_len()) {
            return Err(Error::InvalidRow.into());
        }
        self.offset = 0;
        // Arrow buffers and the selection already belong to the receiving
        // account. Only constants and the chunk directory need a reservation.
        self.held.resize(self.batch.retained_metadata_bytes(None))?;
        Ok(())
    }

    fn position(&self) -> Result<usize, Error> {
        self.batch
            .rows()
            .position(self.offset, self.batch.physical_len())
            .ok_or(Error::InvalidRow)
    }

    pub(in crate::operator) fn head<'a>(
        &'a self,
        layout: &'a RowLayout,
    ) -> Result<SortEntry<'a>, Error> {
        Ok(SortEntry::Input(&self.batch, layout, self.position()?))
    }

    pub(in crate::operator) fn emit<E: From<Error> + From<MemoryLimit>>(
        &mut self,
        output: &mut Columns<'_>,
    ) -> Result<bool, E> {
        // Let the next call forward a wide singleton without copying it
        // into a partially filled batch. Its head is still current on resume.
        let position = self.position()?;
        if !output.is_empty() && Columns::wide_position(&self.batch, position) {
            return Ok(false);
        }
        let more = output.append_position(&self.batch, position)?;
        self.offset += 1;
        if self.offset == self.batch.logical_len() {
            self.batch.clear();
            self.offset = 0;
            self.held.resize(self.batch.retained_metadata_bytes(None))?;
        }
        Ok(more)
    }
}

/// Keep just one lookahead from each side. The source key of a set
/// operation breaks ties in favor of the right input, completing counts
/// before a left row can be emitted.
pub(in crate::operator) struct Merge {
    inputs: [MergeInput; 2],
    done: [bool; 2],
}

impl Merge {
    pub(in crate::operator) fn new(memory: &MemoryBudget) -> Self {
        Self {
            inputs: std::array::from_fn(|_| MergeInput::new(memory)),
            done: [false; 2],
        }
    }

    pub(in crate::operator) fn next<E: From<Error> + From<MemoryLimit>>(
        &mut self,
        keys: &[BoundSortKey<'_>],
        max: NonZeroUsize,
        check: Check<'_, E>,
        mut pull: impl FnMut(usize, &mut DataChunk) -> Result<PullResult, E>,
        child_layouts: [&RowLayout; 2],
        output: &mut Columns<'_>,
    ) -> Result<(), E> {
        for _ in 0..max.get() {
            check()?;
            for (side, input) in self.inputs.iter_mut().enumerate() {
                if self.done[side] || input.batch.logical_len() != 0 {
                    continue;
                }
                if pull(side, &mut input.batch)? == PullResult::End {
                    self.done[side] = true;
                } else {
                    input.loaded::<E>(NonZeroUsize::MIN)?;
                }
            }
            let side = match self.done {
                [true, true] => break,
                [false, true] => 0,
                [true, false] => 1,
                [false, false] => {
                    let left = self.inputs[0].head(child_layouts[0])?;
                    let right = self.inputs[1].head(child_layouts[1])?;
                    usize::from(left.compare(right, keys)?.is_gt())
                }
            };
            if !self.inputs[side].emit::<E>(output)? {
                break;
            }
        }
        Ok(())
    }
}
