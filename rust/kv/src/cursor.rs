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

use engine::{TabletRead, TabletScan};
use engine::ScanRange;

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
            }).map_err(Error::tablet)?)
        };
        Ok(Self { kv, scan })
    }

    pub(super) fn keys(kv: &'a KVStore, read: TabletRead, range: Range) -> Result<impl Iterator<Item = Result<Vec<u8>>> + 'a> {
        let mut scan = if range.is_empty() {
            None
        } else {
            Some(read.scan_keys(ScanRange {
                lower: range.start.as_ref().map(Vec::as_slice),
                upper: range.end.as_ref().map(Vec::as_slice),
                reverse: false,
                limit: usize::MAX,
            }).map_err(Error::tablet)?)
        };
        Ok(std::iter::from_fn(move || {
            let row = scan.as_mut()?.next()?;
            let result = kv.check_health().and_then(|()| decode_key(row.map_err(Error::tablet)?));
            if result.is_err() { scan = None; }
            Some(result)
        }))
    }

    fn advance(&mut self) -> Result<Option<Record>> {
        let Some(scan) = self.scan.as_mut() else { return Ok(None); };
        self.kv.check_health()?;
        let Some((key, row)) = scan.next().transpose().map_err(Error::tablet)? else { return Ok(None); };
        Ok(Some((decode_key(key)?, crate::decode_value(&row.value)?)))
    }
}

fn decode_key(mut key: Vec<u8>) -> Result<Vec<u8>> {
    if key.first() != Some(&1) { return Err(Error::Corrupt("invalid KV key prefix")); }
    key.remove(0);
    Ok(key)
}

impl Iterator for Cursor<'_> {
    type Item = Result<Record>;
    fn next(&mut self) -> Option<Self::Item> {
        let item = self.advance().transpose();
        if !matches!(item, Some(Ok(_))) { self.scan = None; }
        item
    }
}
