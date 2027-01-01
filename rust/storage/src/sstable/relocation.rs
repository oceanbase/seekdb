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

//! Relocate encoded objects while retaining every logical version and ordinal.
use super::*;
use std::sync::Arc;

impl Sstable {
    pub fn extends_past(&self, limit: u64) -> bool {
        self.high > limit
    }

    /// Relocation uses the same root writer and block holds as a normal merge.
    /// The immutable old view stays readable until its last reader drops it.
    pub fn relocate_before(&self, file: &BlockFile, limit: u64, budget: u64) -> Result<Option<Self>> {
        if !self.belongs_to(file) {
            return Err(micro_block::Error::InvalidArgument.into());
        }
        if budget == 0 || !self.extends_past(limit) {
            return Ok(None);
        }
        if let Some(span) = &self.inline {
            let root = self.root.relocate_before(file, limit)?;
            let macros = Index::small(Page::single(self.macros.last(), root.clone())?);
            return Ok(Some(Self {
                spans: self.spans.clone(),
                high: root.physical_end(),
                tablet: self.tablet,
                root,
                single_through: self.single_through,
                has_resolved: self.has_resolved,
                history: self.history,
                transactions: self.transactions.clone(),
                retirement: OnceLock::new(),
                inline: Some(span.clone()),
                macros,
                overflow: Vec::new(),
                layout: self.layout.as_ref().map(Arc::clone),
            }));
        }
        let mut writer = Writer::new_spanning(
            file,
            self.tablet,
            GrowthPolicy {
                max_bytes: 0,
                next_bytes: 0,
            },
            SpaceBudget::default(),
        )?;
        writer.layout = self.layout.clone();
        writer.transactions = self.transactions.clone();
        writer.single_through = self.single_through;
        writer.has_resolved = self.has_resolved;
        writer.history = self.history;
        let mut remaining = budget;
        let mut relocate = |o: &BlockObject| -> Result<BlockObject> {
            if remaining == 0 || o.physical_end() <= limit {
                return Ok(o.clone());
            }
            remaining = remaining.saturating_sub(o.reference().length.get());
            Ok(o.relocate_before(file, limit)?)
        };
        let mut pin = None;
        for i in 0..self.macroblock_count() {
            let (key, entry) = self.macros.entry(i, &mut pin)?;
            writer.link_macro(key.to_vec(), relocate(&entry.object)?, entry.single_through)?;
        }
        for value in &self.overflow {
            writer.overflow.push(relocate(value)?);
        }
        let mut table = writer.finish()?.ok_or(micro_block::Error::InvalidData)?;
        table.spans.clone_from(&self.spans);
        if table.root.physical_end() > limit || table.macros.index_past(limit) {
            return Err(BlockError::Exhausted.into());
        }
        Ok(Some(table))
    }
}
