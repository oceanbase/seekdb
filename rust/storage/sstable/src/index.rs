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

//! One packed key buffer per page. Offsets are bounded by the on-disk index limit.
use super::{directory, BlockError, BlockObject, OnceLock, Result};
use std::ops::Range;

pub(super) struct Macro {
    pub directory: OnceLock<Option<Box<directory::Directory>>>,
    key: Range<u32>,
    pub object: BlockObject,
}

#[derive(Default)]
pub(super) struct PageBuilder {
    entries: Vec<Macro>,
    keys: Vec<u8>,
}

impl PageBuilder {
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn last_key(&self) -> Option<&[u8]> {
        self.entries
            .last()
            .map(|entry| &self.keys[entry.key.start as usize..])
    }

    pub fn push(&mut self, key: &[u8], object: BlockObject) -> Result<()> {
        let start = self.keys.len();
        let end = start
            .checked_add(key.len())
            .and_then(|v| u32::try_from(v).ok())
            .ok_or(micro_block::Error::SizeOverflow)?;
        self.entries.try_reserve(1).map_err(BlockError::Memory)?;
        self.keys
            .try_reserve(key.len())
            .map_err(BlockError::Memory)?;
        self.keys.extend_from_slice(key);
        self.entries.push(Macro {
            key: start as u32..end,
            object,
            directory: OnceLock::new(),
        });
        Ok(())
    }

    pub fn finish(self) -> Page {
        Page {
            entries: self.entries.into_boxed_slice(),
            keys: self.keys.into_boxed_slice(),
        }
    }
}

pub(super) struct Page {
    entries: Box<[Macro]>,
    keys: Box<[u8]>,
}

impl std::ops::Deref for Page {
    type Target = [Macro];
    fn deref(&self) -> &[Macro] {
        &self.entries
    }
}

impl Page {
    pub fn single(key: &[u8], object: BlockObject) -> Result<Self> {
        let mut page = PageBuilder::default();
        page.push(key, object)?;
        Ok(page.finish())
    }

    fn end(&self, entry: &Macro) -> &[u8] {
        &self.keys[entry.key.start as usize..entry.key.end as usize]
    }

    pub fn key(&self, i: usize) -> &[u8] {
        self.end(&self.entries[i])
    }

    pub fn lower_bound(&self, key: &[u8]) -> Option<usize> {
        let i = self.partition_point(|entry| self.end(entry) < key);
        (i < self.len()).then_some(i)
    }
}
