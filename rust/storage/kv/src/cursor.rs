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

use std::{ops::Bound, sync::Arc};

use crate::{runtime::Runtime, Error, Range, Record, Result};
use tablet_storage::TabletRead;
use transaction::ScanRange;

/// Retain a single tablet read and resume each bounded page after its last key.
pub struct Cursor<'a> {
    runtime: &'a Runtime,
    read: TabletRead,
    range: Range,
    page: std::vec::IntoIter<(Vec<u8>, Option<Arc<[u8]>>)>,
    exhausted: bool,
}

impl<'a> Cursor<'a> {
    pub(super) fn new(runtime: &'a Runtime, read: TabletRead, range: Range) -> Self {
        let exhausted = match (&range.start, &range.end) {
            (Bound::Unbounded, _) | (_, Bound::Unbounded) => false,
            (Bound::Included(a), Bound::Included(b)) => a > b,
            (Bound::Included(a) | Bound::Excluded(a), Bound::Included(b) | Bound::Excluded(b)) => {
                a >= b
            }
        };
        Self {
            runtime,
            read,
            range,
            page: Vec::new().into_iter(),
            exhausted,
        }
    }

    fn fill(&mut self, values: bool) -> Result<()> {
        const PAGE_ROWS: usize = 64;
        const PAGE_BYTES: usize = 128 * 1024;
        let range = ScanRange {
            lower: self.range.start.as_ref().map(Vec::as_slice),
            upper: self.range.end.as_ref().map(Vec::as_slice),
            reverse: false,
            limit: PAGE_ROWS,
        };
        let mut page = Vec::new();
        let mut bytes = 0;
        let mut last = None;
        let mut append = |key: Vec<u8>, value: Option<Arc<[u8]>>| -> Result<bool> {
            if key.first() != Some(&1) {
                return Err(Error::Corrupt("invalid KV key prefix"));
            }
            bytes += key.len() + value.as_deref().map_or(0, <[u8]>::len);
            if page.len() + 1 == PAGE_ROWS || bytes >= PAGE_BYTES {
                last = Some(key.clone());
            }
            page.push((key, value));
            Ok(last.is_some())
        };
        if values {
            for row in self.read.scan(range)? {
                let (key, row) = row?;
                if append(key, Some(row.value))? {
                    break;
                }
            }
        } else {
            for key in self.read.scan_keys(range)? {
                if append(key?, None)? {
                    break;
                }
            }
        }
        if let Some(last) = last {
            self.range.start = Bound::Excluded(last);
        } else {
            self.exhausted = true;
        }
        self.page = page.into_iter();
        Ok(())
    }

    fn advance(&mut self, values: bool) -> Result<Option<Record>> {
        if self.exhausted && self.page.len() == 0 {
            return Ok(None);
        }
        self.runtime.check_health()?;
        if self.page.len() == 0 {
            self.fill(values)?;
        }
        let Some((mut key, buffered)) = self.page.next() else {
            return Ok(None);
        };
        let value = if values {
            match buffered {
                Some(bytes) => bytes.to_vec(),
                // A preceding next_key may have populated this page without values.
                None => crate::read_point(&self.read, &key)?
                    .ok_or(Error::Corrupt("pinned KV cursor key disappeared"))?,
            }
        } else {
            Vec::new()
        };
        key.remove(0);
        Ok(Some((key, value)))
    }

    fn next_entry(&mut self, values: bool) -> Option<Result<Record>> {
        let item = self.advance(values);
        if item.is_err() {
            self.page = Vec::new().into_iter();
            self.exhausted = true;
        }
        item.transpose()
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
