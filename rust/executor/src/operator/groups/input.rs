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

//! A transition either reads a selected physical position or replays a tuple
//! that an ordered aggregate, grouping set or window already owns.

use super::{
    BoundSortKey, DataChunk, Error, InputSlot, NullOrder, Oid, RowLayout, ScalarValue, SortKey,
};
use column_batch::Vector;
use sql_types::SqlType;
use std::borrow::Cow;
use std::cmp::Ordering;

#[derive(Clone, Copy)]
pub(super) enum Source<'a> {
    Columns(&'a DataChunk, &'a RowLayout, usize),
    Stored(&'a [ScalarValue]),
}

impl<'a> Source<'a> {
    pub(super) fn value(self, slot: InputSlot) -> Result<Cow<'a, ScalarValue>, Error> {
        match self {
            Self::Stored(row) => Ok(Cow::Borrowed(row.get(slot.0).ok_or(Error::MissingInput)?)),
            Self::Columns(chunk, layout, position) => {
                let column = chunk.columns().get(slot.0).ok_or(Error::MissingInput)?;
                let field = layout.column(slot.0).ok_or(Error::MissingInput)?;
                Ok(match column {
                    Vector::Constant(value) => Cow::Borrowed(value),
                    Vector::Array(_) => Cow::Owned(column.read(&field.sql_type, position)?),
                })
            }
        }
    }

    pub(super) fn is_null(self, slot: InputSlot) -> Result<bool, Error> {
        Ok(match self {
            Self::Stored(row) => row.get(slot.0).ok_or(Error::MissingInput)?.is_null(),
            Self::Columns(chunk, _, position) => chunk
                .columns()
                .get(slot.0)
                .ok_or(Error::MissingInput)?
                .is_null(position)?,
        })
    }

    pub(super) fn bytes(self, slot: InputSlot) -> Result<Option<&'a [u8]>, Error> {
        Ok(match self {
            Self::Stored(row) => row.get(slot.0).ok_or(Error::MissingInput)?.as_bytes()?,
            Self::Columns(chunk, layout, position) => {
                let field = layout.column(slot.0).ok_or(Error::MissingInput)?;
                chunk
                    .columns()
                    .get(slot.0)
                    .ok_or(Error::MissingInput)?
                    .bytes(&field.sql_type, position)?
            }
        })
    }

    pub(super) fn passes(self, filter: Option<InputSlot>) -> Result<bool, Error> {
        match filter {
            None => Ok(true),
            Some(test) => Ok(self.value(test)?.truth()? == values::Truth::True),
        }
    }

    pub(super) fn retain_keys(self, keys: &[SortKey]) -> Result<Vec<ScalarValue>, Error> {
        keys.iter()
            .map(|key| Ok(self.value(key.slot)?.into_owned()))
            .collect()
    }

    pub(super) fn retain(self, start: InputSlot, len: usize) -> Result<Vec<ScalarValue>, Error> {
        let end = start.0.checked_add(len).ok_or(Error::InvalidRow)?;
        match self {
            Self::Stored(row) => Ok(row.get(start.0..end).ok_or(Error::InvalidRow)?.to_vec()),
            Self::Columns(chunk, layout, position) => Ok(chunk
                .materializer(layout)?
                .retain_range(position, start.0..end)?),
        }
    }

    /// Compare in the bound SQL type. Plain strings can use the column bytes
    /// until a change of group or winner requires an owned representative.
    pub(super) fn compare(
        self,
        slot: InputSlot,
        previous: &ScalarValue,
        declaration: &SqlType,
    ) -> Result<Ordering, Error> {
        if matches!(declaration.builtin(), Some(Oid::TEXT | Oid::VARCHAR)) {
            if let Some(rule) = declaration.text_collation() {
                return Ok(match (self.bytes(slot)?, previous.as_bytes()?) {
                    (Some(current), Some(last)) => rule.compare(current, last),
                    (current, last) => current.is_some().cmp(&last.is_some()),
                });
            }
        }
        let current = self.value(slot)?;
        physical_expr::compare_for_ordering(
            current.view(declaration)?,
            previous.view(declaration)?,
            NullOrder::First,
        )
    }

    pub(super) fn same_group(
        self,
        previous: &[ScalarValue],
        keys: &[BoundSortKey<'_>],
    ) -> Result<bool, Error> {
        for (last, bound) in previous.iter().zip(keys) {
            if !self
                .compare(bound.key.slot, last, bound.declaration)?
                .is_eq()
            {
                return Ok(false);
            }
        }
        Ok(true)
    }
}
