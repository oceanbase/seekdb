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

use crate::{disk, runtime::Runtime, Error, PhysicalReadLease, Range, Record, Result, View};
use std::{cmp::Ordering, iter::Peekable, ops::Bound};
use transaction::ScanRange;

enum Value {
    Deleted,
    Resident(Vec<u8>),
    Present,
}

struct Overlay {
    lease: PhysicalReadLease,
    range: Range,
    page: Peekable<std::vec::IntoIter<(Vec<u8>, Value)>>,
    exhausted: bool,
}

impl Overlay {
    fn peek(&mut self, read_value: bool) -> Result<Option<&(Vec<u8>, Value)>> {
        if self.page.peek().is_none() && !self.exhausted {
            let limit = if read_value { 8 } else { 64 };
            let range = ScanRange {
                lower: self.range.start.as_ref().map(Vec::as_slice),
                upper: self.range.end.as_ref().map(Vec::as_slice),
                reverse: false,
                limit,
            };
            let rows: Vec<_> = if read_value {
                self.lease
                    .scan_changes(range)?
                    .into_iter()
                    .map(|row| (row.key, row.value.map_or(Value::Deleted, Value::Resident)))
                    .collect()
            } else {
                self.lease
                    .scan_key_changes(range)?
                    .into_iter()
                    .map(|(key, present)| {
                        (
                            key,
                            if present {
                                Value::Present
                            } else {
                                Value::Deleted
                            },
                        )
                    })
                    .collect()
            };
            self.exhausted = rows.len() < limit;
            if let Some((last, _)) = rows.last() {
                self.range.start = Bound::Excluded(last.clone());
            }
            self.page = rows.into_iter().peekable();
        }
        Ok(self.page.peek())
    }
}

pub struct Cursor<'a> {
    runtime: &'a Runtime,
    disk: Peekable<disk::DiskScan>,
    overlay: Overlay,
    done: bool,
}

impl<'a> Cursor<'a> {
    pub(super) fn new(
        runtime: &'a Runtime,
        lease: PhysicalReadLease,
        disk: &View,
        version: u64,
        range: Range,
    ) -> Result<Self> {
        let done = match (&range.start, &range.end) {
            (Bound::Unbounded, _) | (_, Bound::Unbounded) => false,
            (Bound::Included(a), Bound::Included(b)) => a > b,
            (Bound::Included(a) | Bound::Excluded(a), Bound::Included(b) | Bound::Excluded(b)) => {
                a >= b
            }
        };
        Ok(Self {
            runtime,
            disk: disk.scan(&range, version).peekable(),
            overlay: Overlay {
                lease,
                range,
                page: Vec::new().into_iter().peekable(),
                exhausted: false,
            },
            done,
        })
    }

    fn read(&mut self, read_value: bool) -> Result<Option<Record>> {
        self.runtime.check_health()?;
        loop {
            let order = match (self.overlay.peek(read_value)?, self.disk.peek()) {
                (_, Some(Err(_))) => return Err(self.disk.next().unwrap().err().unwrap()),
                (Some((key, _)), Some(Ok((on_disk, _)))) => key.cmp(on_disk),
                (Some(_), None) => Ordering::Less,
                (None, Some(_)) => Ordering::Greater,
                (None, None) => return Ok(None),
            };
            let (mut key, value) = if order == Ordering::Greater {
                let (key, stored) = self.disk.next().unwrap()?;
                (
                    key,
                    if read_value {
                        stored.read()?.to_vec()
                    } else {
                        Vec::new()
                    },
                )
            } else {
                if order == Ordering::Equal {
                    self.disk.next();
                }
                let (key, value) = self.overlay.page.next().unwrap();
                let value = match value {
                    Value::Deleted => continue,
                    Value::Resident(bytes) => bytes,
                    Value::Present if !read_value => Vec::new(),
                    Value::Present => self
                        .overlay
                        .lease
                        .read_changes(&[&key])?
                        .pop()
                        .flatten()
                        .and_then(|change| change.value)
                        .ok_or(Error::Corrupt("pinned KV row disappeared"))?,
                };
                (key, value)
            };
            if key.first() != Some(&1) {
                return Err(Error::Corrupt("invalid KV key prefix"));
            }
            key.remove(0);
            return Ok(Some((key, value)));
        }
    }

    fn advance(&mut self, read_value: bool) -> Option<Result<Record>> {
        if self.done {
            return None;
        }
        let item = self.read(read_value).transpose();
        self.done = !matches!(item, Some(Ok(_)));
        item
    }

    pub fn next_key(&mut self) -> Option<Result<Vec<u8>>> {
        self.advance(false).map(|row| row.map(|(key, _)| key))
    }
}

impl Iterator for Cursor<'_> {
    type Item = Result<Record>;
    fn next(&mut self) -> Option<Self::Item> {
        self.advance(true)
    }
}
