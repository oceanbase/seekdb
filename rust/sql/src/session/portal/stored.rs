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

use super::{row_payload, Row};
use crate::session::{write, Labels, ObjectNames, SavedLabels};
use crate::SelectColumn;
use executor::{MemoryBudget, Reservation};
use std::collections::VecDeque;

struct Block {
    rows: std::vec::IntoIter<Row>,
    _memory: Reservation,
}

pub(in crate::session) struct Stored {
    blocks: VecDeque<Block>,
    labels: SavedLabels,
    budget: MemoryBudget,
    metadata: Reservation,
    columns: Vec<SelectColumn>,
}

impl Stored {
    pub(in crate::session) fn new(budget: MemoryBudget) -> Self {
        Self {
            blocks: VecDeque::new(),
            labels: SavedLabels::default(),
            metadata: budget.reserve(),
            budget,
            columns: Vec::new(),
        }
    }

    pub(in crate::session) fn append(
        &mut self,
        columns: &[SelectColumn],
        rows: Vec<Row>,
        names: ObjectNames<'_>,
    ) -> error::Result<()> {
        if self.columns.is_empty() {
            self.metadata.grow(column_bytes(columns))?;
            self.columns = columns.to_vec();
        }
        let live;
        let labels = match names.labels {
            Some(Labels::Live(access)) => {
                live = write::save_labels(access, columns, &rows)?;
                Some(&live)
            }
            Some(Labels::Saved(saved)) => Some(saved),
            None => None,
        };
        if let Some(labels) = labels {
            for (key, name) in &labels.objects {
                if !self.labels.objects.contains_key(key) {
                    self.metadata.grow(size_of_val(key) + size_of_val(name) + name.len())?;
                    self.labels.objects.insert(*key, name.clone());
                }
            }
            for (id, fields) in &labels.records {
                if !self.labels.records.contains_key(id) {
                    self.metadata.grow(size_of_val(id) + size_of_val(fields) + size_of_val(fields.as_slice()))?;
                    self.labels.records.insert(*id, fields.clone());
                }
            }
        }
        let mut input = rows.into_iter();
        while input.len() > 0 {
            let mut memory = self.budget.reserve();
            memory.grow(2 * size_of::<Block>())?;
            let mut chunk = Vec::new();
            for row in input.by_ref().take(64) {
                memory.grow(row_payload(&row))?;
                memory.reserve_slot(&mut chunk)?;
                chunk.push(row);
            }
            self.blocks.push_back(Block { rows: chunk.into_iter(), _memory: memory });
        }
        Ok(())
    }

    pub(in crate::session) fn read(
        &mut self,
        limit: usize,
        mut emit: impl FnMut(&[SelectColumn], Vec<Row>, ObjectNames<'_>) -> error::Result<()>,
    ) -> error::Result<usize> {
        let mut count = 0;
        while count < limit {
            let Some(block) = self.blocks.front_mut() else { break };
            let rows = block.rows.by_ref().take(limit - count).collect::<Vec<_>>();
            count += rows.len();
            emit(&self.columns, rows, ObjectNames::new(Some(Labels::Saved(&self.labels))))?;
            if block.rows.len() == 0 {
                self.blocks.pop_front();
            }
        }
        Ok(count)
    }
}

pub(in crate::session) fn column_bytes(columns: &[SelectColumn]) -> usize {
    columns.iter().fold(size_of_val(columns), |total, field| {
        total.saturating_add(
            field.name.len()
                + field.original_name.len()
                + field.schema.len()
                + field.table.len()
                + field.original_table.len(),
        )
    })
}
