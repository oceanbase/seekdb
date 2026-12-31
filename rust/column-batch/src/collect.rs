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

use crate::{BatchError, ColumnWriter, DataChunk, RowSet, Vector, VectorCache};
use sql_types::RowLayout;
use values::Error;

/// Coalesce single-row deliveries without re-evaluating the next row or
/// copying a shared projection once per output position.
pub struct RowCollector<'a> {
    layout: &'a RowLayout,
    cache: &'a VectorCache,
    capacity: usize,
    count: usize,
    slots: Vec<(usize, Option<ColumnWriter<'a>>)>,
}

impl<'a> RowCollector<'a> {
    pub fn new(layout: &'a RowLayout, cache: &'a VectorCache, capacity: usize) -> Self {
        Self {
            layout,
            cache,
            capacity,
            count: 0,
            slots: Vec::new(),
        }
    }

    /// Estimate additional capacity before borrowing the next row. When
    /// sharing changes, the new slot may also need a copy of its prefix.
    /// Small changes can stay in the same batch.
    pub fn append_bytes(&self, row: &DataChunk) -> usize {
        if row.columns.len() != self.layout.len() {
            return usize::MAX;
        }
        if self.slots.is_empty() {
            return row.buffer_bytes();
        }
        let sources = row.shared_slots(self.layout);
        let incoming = |slot| sources.get(slot).copied().unwrap_or(slot);
        let mut bytes = 0usize;
        let mut detached = std::collections::HashSet::new();
        for (slot, (owner, target)) in self.slots.iter().enumerate() {
            if target.is_none() {
                if incoming(slot) == incoming(*owner) || !detached.insert((*owner, incoming(slot)))
                {
                    continue;
                }
                let Some(prefix) = &self.slots[*owner].1 else {
                    return usize::MAX;
                };
                bytes = bytes.saturating_add(prefix.detached_bytes());
            }
            bytes = bytes.saturating_add(row.columns[slot].buffer_bytes());
        }
        bytes
    }

    /// Returns the number of bytes held in the distinct columns so far.
    /// Consume the builder so a failed append cannot publish a partial row.
    pub fn append(mut self, row: &DataChunk) -> Result<(Self, usize), BatchError> {
        if row.logical_len() != 1
            || self.count >= self.capacity
            || self.capacity > crate::MAX_ROWS
            || self.layout.len() != row.columns.len()
        {
            return Err(Error::InvalidRow.into());
        }
        let index = row
            .rows
            .position(0, row.physical_len)
            .ok_or(Error::MissingInput)?;
        let writer = |slot: usize| {
            ColumnWriter::new(
                &self.layout.columns()[slot].sql_type,
                self.capacity,
                self.cache,
            )
        };
        let sources = row.shared_slots(self.layout);
        let incoming = |slot| sources.get(slot).copied().unwrap_or(slot);
        if self.count == 0 {
            for slot in 0..self.layout.len() {
                self.slots.push(match incoming(slot) {
                    owner if owner != slot => (owner, None),
                    _ => (slot, Some(writer(slot)?)),
                });
            }
        }
        // Another Append branch may have different aliases. Detach the
        // shared prefix before either slot receives the new value.
        let mut detached = std::collections::HashMap::new();
        for slot in 0..self.slots.len() {
            let owner = self.slots[slot].0;
            if owner != slot && incoming(slot) != incoming(owner) {
                // All slots with the same history and the same new array
                // remain aliases, even when their old owner diverges.
                let target = *detached.entry((owner, incoming(slot))).or_insert(slot);
                if target != slot {
                    self.slots[slot] = (target, None);
                    continue;
                }
                let shared = self.slots[owner].1.as_mut().ok_or(Error::InvalidRow)?;
                let prefix = std::mem::replace(shared, writer(owner)?).seal_written()?;
                let mut separate = writer(slot)?;
                for previous in 0..self.count {
                    shared.append_from(&prefix, previous)?;
                    separate.append_from(&prefix, previous)?;
                }
                self.slots[slot] = (slot, Some(separate));
            }
        }
        let mut bytes = 0usize;
        for ((_, target), source) in self.slots.iter_mut().zip(&row.columns) {
            if let Some(target) = target {
                if !source.matches(target.sql_type(), row.physical_len) {
                    return Err(Error::TypeMismatch.into());
                }
                target.append_from(source, index)?;
                bytes = bytes.saturating_add(target.bytes_written());
            }
        }
        self.count += 1;
        Ok((self, bytes))
    }

    pub fn finish(self, output: &mut DataChunk) -> Result<(), BatchError> {
        let mut columns: Vec<Vector> = Vec::with_capacity(self.slots.len());
        for (owner, writer) in self.slots {
            columns.push(match writer {
                Some(writer) => writer.seal_retained()?,
                None => columns[owner].clone(),
            });
        }
        output.replace(self.layout, self.count, columns, RowSet::All)?;
        Ok(())
    }
}
