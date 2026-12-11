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

//! Read the newest visible version across pinned SSTables in key order.

use super::{Table, DATASET};
use crate::{Error, Range, Result};
use sstable::{CommittedEntry, OwnedRows, StoredValue};
use std::{cmp::Ordering, ops::Bound};
use transaction::{FrozenTabletData, TabletPublication};

#[derive(Default)]
pub(crate) struct View {
    pub(super) coverage: Option<TabletPublication>,
    // Oldest first. Successive runs cover disjoint commit-version intervals.
    pub(super) tables: Vec<Table>,
}

impl View {
    pub(crate) fn coverage(&self) -> Option<TabletPublication> {
        self.coverage
    }

    pub(crate) fn get(&self, key: &[u8], version: u64) -> Result<Option<Vec<u8>>> {
        let mut start = sstable::row_prefix(DATASET, key);
        let end = after_row(start.clone());
        start.extend_from_slice(&(!version).to_be_bytes());
        let range = (Bound::Included(start), Bound::Excluded(end));
        for table in self.tables.iter().rev() {
            if let Some(row) = table.data.rows(range.clone(), false).next().transpose()? {
                return match row.data {
                    FrozenTabletData::Value(value) => Ok(Some(value.to_vec())),
                    FrozenTabletData::Delete(_) => Ok(None),
                    _ => Err(Error::Corrupt("unexpected disk value")),
                };
            }
        }
        Ok(None)
    }

    pub(crate) fn scan(&self, range: &Range, version: u64) -> DiskScan {
        let start = match &range.start {
            Bound::Included(key) => Bound::Included(sstable::row_prefix(DATASET, key)),
            Bound::Excluded(key) => Bound::Included(after_row(sstable::row_prefix(DATASET, key))),
            Bound::Unbounded => Bound::Unbounded,
        };
        let end = match &range.end {
            Bound::Included(key) => Bound::Excluded(after_row(sstable::row_prefix(DATASET, key))),
            Bound::Excluded(key) => Bound::Excluded(sstable::row_prefix(DATASET, key)),
            Bound::Unbounded => Bound::Unbounded,
        };
        DiskScan {
            merge: Merge::new(&self.tables, (start, end)),
            version,
            previous: None,
        }
    }
}

// All encoded versions of a key start with the same zero-terminated prefix.
fn after_row(mut prefix: Vec<u8>) -> Vec<u8> {
    *prefix.last_mut().unwrap() = 1;
    prefix
}

struct Run {
    rows: OwnedRows,
    head: Option<CommittedEntry>,
    ended: bool,
}

pub(super) struct Merge {
    runs: Vec<Run>,
    failed: bool,
}

impl Merge {
    pub(super) fn new(tables: &[Table], bounds: (Bound<Vec<u8>>, Bound<Vec<u8>>)) -> Self {
        Self {
            runs: tables
                .iter()
                .map(|t| Run {
                    rows: t.data.owned_rows(bounds.clone()),
                    head: None,
                    ended: false,
                })
                .collect(),
            failed: false,
        }
    }

    fn next_row(&mut self) -> Result<Option<CommittedEntry>> {
        let mut best: Option<(usize, &CommittedEntry)> = None;
        for (i, run) in self.runs.iter_mut().enumerate() {
            if run.head.is_none() && !run.ended {
                run.head = run.rows.next().transpose()?;
                run.ended = run.head.is_none();
            }
            if let Some(row) = run.head.as_ref() {
                let ordering = best
                    .map(|(_, current)| {
                        row.key
                            .cmp(&current.key)
                            .then_with(|| current.version.cmp(&row.version))
                    })
                    .unwrap_or(Ordering::Less);
                match ordering {
                    Ordering::Less => best = Some((i, row)),
                    Ordering::Equal => return Err(Error::Corrupt("overlapping KV version")),
                    Ordering::Greater => {}
                }
            }
        }
        let index = best.map(|(i, _)| i);
        Ok(index.and_then(|i| self.runs[i].head.take()))
    }
}

impl Iterator for Merge {
    type Item = Result<CommittedEntry>;
    fn next(&mut self) -> Option<Self::Item> {
        if self.failed {
            return None;
        }
        let result = self.next_row();
        self.failed = result.is_err();
        result.transpose()
    }
}

pub(crate) struct DiskScan {
    merge: Merge,
    version: u64,
    previous: Option<Vec<u8>>,
}

impl Iterator for DiskScan {
    type Item = Result<(Vec<u8>, StoredValue)>;
    fn next(&mut self) -> Option<Self::Item> {
        for item in self.merge.by_ref() {
            let row = match item {
                Ok(row) => row,
                Err(error) => return Some(Err(error)),
            };
            if row.version > self.version || self.previous.as_ref() == Some(&row.key) {
                continue;
            }
            self.previous = Some(row.key.clone());
            if !row.deleted {
                return Some(Ok((row.key, row.payload)));
            }
        }
        None
    }
}
