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

use tablet_storage::{TabletRead, TabletScan};
use transaction::ScanRange;

use crate::{Error, KVStore, Range, Record, Result};

pub struct Cursor<'a> {
    kv: &'a KVStore,
    scan: Option<TabletScan>,
}

impl<'a> Cursor<'a> {
    pub(super) fn new(kv: &'a KVStore, read: TabletRead, range: Range) -> Result<Self> {
        let scan = if range.is_empty() {
            None
        } else {
            Some(read.scan(ScanRange {
                lower: range.start.as_ref().map(Vec::as_slice),
                upper: range.end.as_ref().map(Vec::as_slice),
                reverse: false,
                limit: usize::MAX,
            })?)
        };
        Ok(Self { kv, scan })
    }

    fn advance(&mut self, values: bool) -> Result<Option<Record>> {
        let Some(scan) = self.scan.as_mut() else {
            return Ok(None);
        };
        self.kv.check_health()?;
        let (mut key, value) = if values {
            let Some((key, row)) = scan.next().transpose()? else {
                return Ok(None);
            };
            (key, crate::decode_value(&row.value)?)
        } else {
            let Some(key) = scan.next_key().transpose()? else {
                return Ok(None);
            };
            (key, Vec::new())
        };
        if key.first() != Some(&1) {
            return Err(Error::Corrupt("invalid KV key prefix"));
        }
        key.remove(0);
        Ok(Some((key, value)))
    }

    fn next_entry(&mut self, values: bool) -> Option<Result<Record>> {
        let item = self.advance(values).transpose();
        if !matches!(item, Some(Ok(_))) {
            self.scan = None;
        }
        item
    }

    pub fn next_key(&mut self) -> Option<Result<Vec<u8>>> {
        self.next_entry(false).map(|row| row.map(|(key, _)| key))
    }
}

impl Iterator for Cursor<'_> {
    type Item = Result<Record>;

    fn next(&mut self) -> Option<Self::Item> {
        self.next_entry(true)
    }
}
