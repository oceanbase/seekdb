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
        self.root.physical_end() > limit
            || self.macros.iter().any(|m| m.object.physical_end() > limit)
            || self.overflow.iter().any(|o| o.physical_end() > limit)
    }

    /// Relocation uses the same root writer and block holds as a normal merge.
    /// The immutable old view stays readable until its last reader drops it.
    pub fn relocate_before(
        &self,
        file: &BlockFile,
        limit: u64,
        budget: u64,
    ) -> Result<Option<Self>> {
        if !self.belongs_to(file) {
            return Err(micro_block::Error::InvalidArgument.into());
        }
        if !self.extends_past(limit) {
            return Ok(None);
        }
        if let Some(span) = &self.macros[0].inline {
            let root = self.root.relocate_before(file, limit)?;
            let leaf = Macro {
                end_key: self.macros[0].end_key.clone(),
                object: root.clone(),
                inline: Some(span.clone()),
                directory: OnceLock::new(),
            };
            return Ok(Some(Self {
                tablet: self.tablet,
                root,
                single_through: self.single_through,
                transactions: self.transactions.clone(),
                pins: OnceLock::new(),
                macros: vec![leaf],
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
        let mut remaining = budget;
        let mut relocate = |o: &BlockObject| -> Result<BlockObject> {
            if remaining == 0 || o.physical_end() <= limit {
                return Ok(o.clone());
            }
            remaining = remaining.saturating_sub(o.reference().length.get());
            Ok(o.relocate_before(file, limit)?)
        };
        for b in &self.macros {
            writer.link_macro(b.end_key.clone(), relocate(&b.object)?)?;
        }
        for value in &self.overflow {
            writer.overflow.push(relocate(value)?);
        }
        let table = writer.finish()?.ok_or(micro_block::Error::InvalidData)?;
        if table.root.physical_end() > limit {
            return Err(BlockError::Exhausted.into());
        }
        Ok(Some(table))
    }
}
