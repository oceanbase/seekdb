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

//! An ordered aggregate owns its keys, rendered items and any row declarations.
//! Different aggregates over the same input can request unrelated orders.
use super::{Error, GroupError, MemoryLimit, RowLayout, ScalarValue, SortKey};
use crate::operator::memory::Reservation;
use crate::operator::spill::SortRow;

#[derive(Default)]
pub(super) struct ArrayState {
    pub(super) items: Vec<Option<String>>,
    pub(super) layouts: values::record::ArrayLayouts,
    keys: Vec<SortRow>,
}

pub(super) fn reserve<T>(buffer: &mut Vec<T>, memory: &mut Reservation) -> Result<(), MemoryLimit> {
    if buffer.len() == buffer.capacity() {
        let before = buffer.capacity();
        let extra = before.max(4);
        memory.grow(extra.saturating_mul(size_of::<T>()))?;
        buffer.try_reserve_exact(extra).map_err(|_| MemoryLimit)?;
        memory.grow((buffer.capacity() - before - extra).saturating_mul(size_of::<T>()))?;
    }
    Ok(())
}

impl ArrayState {
    pub(super) fn push(
        &mut self,
        item: Option<String>,
        row: &[ScalarValue],
        order: &[SortKey],
        memory: &mut Reservation,
    ) -> Result<(), GroupError> {
        if !order.is_empty() {
            let values = super::group_keys(row, order)?;
            let key = SortRow::new(values, self.items.len(), false)?;
            memory.grow(key.retained_bytes())?;
            memory.reserve_slot(&mut self.keys)?;
            self.keys.push(key);
        }
        memory.grow(item.as_ref().map_or(0, String::capacity))?;
        memory.reserve_slot(&mut self.items)?;
        self.items.push(item);
        Ok(())
    }

    pub(super) fn sort<E: From<Error>>(
        &mut self,
        order: &[SortKey],
        distinct: bool,
        layout: &RowLayout,
        check: &dyn Fn() -> Result<(), E>,
    ) -> Result<(), E> {
        if self.keys.is_empty() {
            return Ok(());
        }
        let mut keys = SortKey::bind_all(order, layout)?;
        // Declarations come from the input layout, but the retained rows
        // hold only the ORDER BY values in key order.
        for (i, key) in keys.iter_mut().enumerate() {
            key.key.slot = physical_expr::InputSlot(i);
        }
        crate::operator::sort::sort(&mut self.keys, &keys, check)?;
        // Each sorted position names its old position. Consume each cycle
        // in place without copying the rendered payloads or allocating a
        // second output array.
        for start in 0..self.keys.len() {
            let mut dest = start;
            loop {
                let src = std::mem::replace(&mut self.keys[dest].ordinal, dest);
                if src == start {
                    break;
                }
                self.items.swap(dest, src);
                self.layouts.swap(dest, src);
                dest = src;
            }
        }
        if distinct {
            // Keep the first row from each peer group, using every ORDER
            // BY operator even if several keys name the same argument.
            let mut end = 1;
            for index in 1..self.keys.len() {
                if index.is_multiple_of(1024) { check()?; }
                if !crate::operator::sort::compare(&self.keys[index-1], &self.keys[index], &keys)?.is_eq() {
                    self.items.swap(end, index);
                    self.layouts.swap(end, index);
                    end += 1;
                }
            }
            self.items.truncate(end);
            self.layouts.truncate(end);
        }
        Ok(())
    }
}
