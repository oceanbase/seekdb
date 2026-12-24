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

use catalog_storage::{Edit, View};
use storage_row::{Mutation, ScanRange, TabletId};
use std::ops::Bound::{Excluded, Included, Unbounded};

/// Reads and writes for a resolved primary or secondary key space.
pub(crate) struct Records<'a> {
    pub tablet: TabletId,
    pub snapshot: &'a dyn View,
}

impl Records<'_> {
    pub fn get(&self, key: &[u8]) -> error::Result<Option<Vec<u8>>> {
        self.snapshot.get(self.tablet, key)
    }

    /// Keep scanning independent of the row type and visit rows in storage order.
    pub fn scan(
        &self,
        lower: &[u8],
        upper: Option<&[u8]>,
        visit: &mut dyn FnMut(&[u8], &[u8]) -> crate::Result<()>,
    ) -> crate::Result<()> {
        let rows = self.snapshot.scan(
            self.tablet,
            ScanRange {
                lower: Included(lower),
                upper: upper.map_or(Unbounded, Excluded),
                reverse: false,
                limit: usize::MAX,
            },
        )?;
        for row in rows {
            let (key, value) = row?;
            visit(&key, &value)?;
        }
        Ok(())
    }

    pub fn change(
        &self,
        tx: &dyn Edit,
        key: &[u8],
        before: Option<&[u8]>,
        after: Option<&[u8]>,
    ) -> error::Result<()> {
        let change = match (before, after) {
            (None, Some(value)) => Mutation::insert(key, value),
            (Some(old), None) => Mutation::delete_row(key, Some(key), old),
            (Some(old), Some(value)) if old != value => Mutation::update(key, value, old),
            _ => return Ok(()),
        };
        tx.change(self.tablet, change)
    }
}
