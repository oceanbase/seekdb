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

use std::num::NonZeroU64;
use std::ops::Bound::Unbounded;
use std::time::{Duration, Instant};

use native_catalog::Index;
use transaction::{
    BaseRow, InsertBase, Mutation, ScanRange, Snapshot, Statement, TabletId, Transaction,
};

use super::{Ddl, QueryError};

type IndexKey<'a> = dyn FnMut(&[u8], &[u8]) -> Result<Option<Vec<u8>>, QueryError> + 'a;

impl Ddl<'_> {
    fn insert_backfill_key(
        &self,
        tx: &Transaction,
        statement: &Statement,
        index: &Index,
        key: &[u8],
        primary: &[u8],
    ) -> Result<(), QueryError> {
        if index.unique {
            self.storage.transaction_engine().insert_statement_batch(
                tx,
                statement,
                index.tablet,
                &[Mutation::insert(key, primary)],
                InsertBase {
                    upper_version: 0,
                    physical_after: 0,
                    physical_through: 0,
                    rows: &[BaseRow::Absent],
                },
            )
        } else {
            self.storage.transaction_engine().write_statement_batch(
                tx,
                statement,
                index.tablet,
                &[Mutation::put(key, primary)],
            )
        }
        .map_err(QueryError::Transaction)
    }

    pub(super) fn backfill_index(
        &self,
        tx: &Transaction,
        table: TabletId,
        revision: NonZeroU64,
        index: &Index,
        project: &mut IndexKey<'_>,
    ) -> Result<(), QueryError> {
        let initial = self
            .storage
            .transaction_engine()
            .snapshot(None)
            .map_err(QueryError::Transaction)?;
        let source = self
            .storage
            .tablets()
            .pin_read(table, &initial)
            .map_err(QueryError::tablet)?;
        let rows = source
            .scan(ScanRange {
                lower: Unbounded,
                upper: Unbounded,
                reverse: false,
                limit: usize::MAX,
            })
            .map_err(QueryError::tablet)?;
        let statement = self
            .storage
            .transaction_engine()
            .begin_statement(tx)
            .map_err(QueryError::Transaction)?;
        let result: Result<(), QueryError> = (|| {
            for row in rows {
                let (primary, row) = row.map_err(QueryError::tablet)?;
                if let Some(key) = project(&primary, &row.value)? {
                    self.insert_backfill_key(tx, &statement, index, &key, &primary)?;
                }
            }
            Ok(())
        })();
        let end = self
            .storage
            .transaction_engine()
            .end_statement(tx, &statement, result.is_err());
        result?;
        end.map_err(QueryError::Transaction)?;
        drop(source);

        // Catch up while the table still accepts writes. Only changes arriving
        // during this pass or while waiting for admission remain at cutover.
        let caught_up = self
            .storage
            .transaction_engine()
            .snapshot(None)
            .map_err(QueryError::Transaction)?;
        self.catch_up_index(tx, table, index, &initial, &caught_up, project)?;
        drop(initial);

        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match self
                .storage
                .stage_tablet_write_revision(tx, table, revision)
            {
                Err(storage_engine::Error::Transaction(transaction::Error::Conflict))
                    if Instant::now() < deadline =>
                {
                    std::thread::sleep(Duration::from_millis(2));
                }
                result => {
                    result.map_err(QueryError::storage)?;
                    break;
                }
            }
        }
        let cutover = self
            .storage
            .transaction_engine()
            .snapshot(None)
            .map_err(QueryError::Transaction)?;
        self.catch_up_index(tx, table, index, &caught_up, &cutover, project)
    }

    fn catch_up_index(
        &self,
        tx: &Transaction,
        table: TabletId,
        index: &Index,
        earlier: &Snapshot,
        later: &Snapshot,
        project: &mut IndexKey<'_>,
    ) -> Result<(), QueryError> {
        if earlier.version() == later.version() {
            return Ok(());
        }
        let changes = later
            .committed_rows_since(earlier, table)
            .map_err(QueryError::Transaction)?;
        let before = self
            .storage
            .tablets()
            .pin_read(table, earlier)
            .map_err(QueryError::tablet)?;
        let after = self
            .storage
            .tablets()
            .pin_read(table, later)
            .map_err(QueryError::tablet)?;
        let statement = self
            .storage
            .transaction_engine()
            .begin_statement(tx)
            .map_err(QueryError::Transaction)?;
        let result: Result<(), QueryError> = (|| {
            let mut previous = None;
            let mut unique_insertions = Vec::new();
            for change in changes {
                let primary = change.map_err(QueryError::Transaction)?.key;
                if previous.as_ref() == Some(&primary) {
                    continue;
                }
                let mut key_at = |read: &tablet_storage::TabletRead| {
                    read.get_many(&[&primary])
                        .map_err(QueryError::tablet)?
                        .pop()
                        .flatten()
                        .map(|row| project(&primary, &row.value))
                        .transpose()
                        .map(Option::flatten)
                };
                let old = key_at(&before)?;
                let new = key_at(&after)?;
                if old != new {
                    if let Some(key) = &old {
                        self.storage
                            .transaction_engine()
                            .write_statement_batch(
                                tx,
                                &statement,
                                index.tablet,
                                &[Mutation::delete_row(key, Some(key), &primary)],
                            )
                            .map_err(QueryError::Transaction)?;
                    }
                    if let Some(key) = new {
                        if index.unique {
                            unique_insertions.push((key, primary.clone()));
                        } else {
                            self.insert_backfill_key(tx, &statement, index, &key, &primary)?;
                        }
                    }
                }
                previous = Some(primary);
            }
            // A value may move to a different primary key within this WAL window.
            for (key, primary) in unique_insertions {
                self.insert_backfill_key(tx, &statement, index, &key, &primary)?;
            }
            Ok(())
        })();
        let end = self
            .storage
            .transaction_engine()
            .end_statement(tx, &statement, result.is_err());
        result?;
        end.map_err(QueryError::Transaction)
    }
}
