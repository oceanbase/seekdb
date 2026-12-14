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

use transaction::FrozenTabletData;

use crate::{Error, TabletView, row_namespace, row_prefix};

#[derive(Default)]
pub(crate) struct CommittedScan {
    resume: Vec<u8>,
    selected: Option<Vec<u8>>,
}

impl CommittedScan {
    /// Visit the visible values from one pinned physical snapshot. Count old
    /// versions and tombstones against the same budget as visible values.
    pub(crate) fn visit(
        &mut self,
        physical: &TabletView,
        version: u64,
        remaining: &mut usize,
        deadline: Instant,
        mut visit: impl FnMut(&[u8]) -> Result<(), Error>,
    ) -> Result<bool, Error> {
        let mut range = storage_metadata::Range::prefix(&row_namespace(physical.tablet));
        if !self.resume.is_empty() {
            range.start = Bound::Excluded(self.resume.clone());
        }
        let mut cursor = physical.disk_rows(range, false);
        while *remaining > 0 && Instant::now() < deadline {
            *remaining -= 1;
            let Some(row) = cursor.next().transpose()? else {
                return Ok(true);
            };
            self.resume = row_prefix(physical.tablet, &row.key);
            self.resume.extend_from_slice(&(!row.version).to_be_bytes());
            if row.version <= version && self.selected.as_ref() != Some(&row.key) {
                match row.data {
                    FrozenTabletData::Value(value) => visit(&value)?,
                    FrozenTabletData::Delete(_) => (),
                    _ => return Err(Error::Corrupt),
                }
                self.selected = Some(row.key);
            }
        }
        Ok(false)
    }
}
