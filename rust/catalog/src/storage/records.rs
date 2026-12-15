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

use engine::{Mutation, ScanRange, Snapshot, StorageEngine, TabletError, TabletId, Transaction};
use std::ops::Bound::{Excluded, Included, Unbounded};

/// Reads and writes for a resolved primary or secondary key space.
pub(crate) struct Records<'a> {
    pub engine: &'a StorageEngine,
    pub tablet: TabletId,
    pub snapshot: &'a Snapshot,
}

impl Records<'_> {
    pub fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, TabletError> {
        let read = self.engine.read(self.tablet, self.snapshot, None)?;
        Ok(read
            .get_many(&[key])?
            .pop()
            .flatten()
            .map(|r| r.value.to_vec()))
    }

    pub fn range<T, E: From<TabletError>>(
        &self,
        lower: &[u8],
        upper: Option<&[u8]>,
        mut decode: impl FnMut(&[u8], &[u8]) -> Result<T, E>,
    ) -> Result<Vec<T>, E> {
        let read = self.engine.read(self.tablet, self.snapshot, None)?;
        let rows = read.scan(ScanRange {
            lower: Included(lower),
            upper: upper.map_or(Unbounded, Excluded),
            reverse: false,
            limit: usize::MAX,
        })?;
        rows.map(|row| {
            let (key, row) = row?;
            decode(&key, &row.value)
        })
        .collect()
    }

    pub fn change(
        &self,
        tx: &Transaction,
        key: &[u8],
        before: Option<&[u8]>,
        after: Option<&[u8]>,
    ) -> Result<(), TabletError> {
        let change = match (before, after) {
            (None, Some(value)) => Mutation::insert(key, value),
            (Some(old), None) => Mutation::delete_row(key, Some(key), old),
            (Some(old), Some(value)) if old != value => Mutation::update(key, value, old),
            _ => return Ok(()),
        };
        let start = std::time::Instant::now();
        let (timeout, expired) = tx.wait_limit(start);
        loop {
            let stmt = self
                .engine
                .begin_statement(tx)
                .map_err(TabletError::Transaction)?;
            let write = self
                .engine
                .write_or_watch(tx, &stmt, self.tablet.into(), change);
            let end = self.engine.end_statement(tx, &stmt, write.is_err());
            match write {
                Ok(()) => {
                    end.map_err(TabletError::Transaction)?;
                    engine::catalog_step("record");
                    return Ok(());
                }
                Err(engine::WriteError::Tablet(err)) => return Err(err),
                Err(engine::WriteError::Conflict(release)) => {
                    end.map_err(TabletError::Transaction)?;
                    let remaining = timeout.saturating_sub(start.elapsed());
                    let ready = match release {
                        Some(release) => tx
                            .wait_interruptible(remaining, |d| release.wait(d))
                            .map_err(TabletError::Transaction)?,
                        None => !remaining.is_zero(),
                    };
                    if !ready {
                        return Err(TabletError::Transaction(expired));
                    }
                    if change.is_insert() {
                        let current = self
                            .engine
                            .catalog_snapshot(tx)
                            .map_err(TabletError::Transaction)?;
                        if (Records {
                            snapshot: &current,
                            ..*self
                        })
                        .get(key)?
                        .is_some()
                        {
                            return Err(TabletError::Transaction(
                                engine::TransactionError::Outcome(error::transaction::Failure::DuplicateKey { row: 0 }),
                            ));
                        }
                    }
                }
            }
        }
    }
}
