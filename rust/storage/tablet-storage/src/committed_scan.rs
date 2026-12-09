// Copyright (c) 2026 OceanBase.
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

use std::{ops::Bound, time::Instant};

use transaction::TabletId;

use crate::{Error, decode_key, key_version, prefix};

#[derive(Default)]
pub(crate) struct CommittedScan {
    resume: Vec<u8>,
    selected: Vec<u8>,
}

impl CommittedScan {
    /// Visit the visible values from one pinned physical snapshot. Count old
    /// versions and tombstones against the same budget as visible values.
    pub(crate) fn visit(
        &mut self,
        snapshot: &kv::Snapshot,
        tablet: TabletId,
        version: u64,
        remaining: &mut usize,
        deadline: Instant,
        mut visit: impl FnMut(&[u8]) -> Result<(), Error>,
    ) -> Result<bool, Error> {
        let mut range = kv::Range::prefix(&prefix(1, tablet));
        if !self.resume.is_empty() {
            range.start = Bound::Excluded(self.resume.clone());
        }
        let mut cursor = snapshot.scan(range)?;
        while *remaining > 0 && Instant::now() < deadline {
            let mut selected = false;
            let record = cursor.next_where(|key| {
                *remaining -= 1;
                selected = key_version(key).map_or(true, |scn| {
                    scn <= version && self.selected.as_slice() != &key[..key.len() - 8]
                });
                selected || *remaining == 0 || Instant::now() >= deadline
            });
            let Some(record) = record else {
                *remaining = remaining.saturating_sub(1);
                return Ok(true);
            };
            let (key, value) = record?;
            if selected {
                decode_key(&key)?;
                match value.split_first() {
                    Some((0, row)) => visit(row)?,
                    Some((1, _)) => {}
                    _ => return Err(Error::Corrupt),
                }
                self.selected.clear();
                self.selected.extend_from_slice(&key[..key.len() - 8]);
            }
            self.resume = key;
        }
        Ok(false)
    }
}
