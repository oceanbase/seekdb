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

use error::transaction::Failure as TxFailure;
use std::num::NonZeroU64;
use std::ops::Bound::Unbounded;
use std::time::{Duration, Instant};

use engine::{Mutation, ScanRange, Snapshot, StagedTablet, Statement, TabletId};

use super::{Ddl, QueryError};

type IndexKey<'a> = dyn FnMut(&[u8], &[u8]) -> Result<Option<Vec<u8>>, QueryError> + 'a;

fn insert_backfill_key(
    target: &StagedTablet<'_>,
    statement: &Statement,
    unique: bool,
    key: &[u8],
    primary: &[u8],
) -> Result<(), QueryError> {
    let mutation = if unique {
        Mutation::insert(key, primary)
    } else {
        Mutation::put(key, primary)
    };
    target
        .write(statement, mutation)
        .map_err(QueryError::Transaction)
}

impl Ddl<'_> {
    pub(super) fn backfill_index(
        &self,
        target: &StagedTablet<'_>,
        table: TabletId,
        revision: NonZeroU64,
        unique: bool,
        project: &mut IndexKey<'_>,
    ) -> Result<(), QueryError> {
        let tx = target.transaction();
        let initial = self
            .storage
            .snapshot(None)
            .map_err(QueryError::Transaction)?;
        let source = self
            .storage
            .read(table, &initial, None)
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
            .begin_statement(tx)
            .map_err(QueryError::Transaction)?;
        let result: Result<(), QueryError> = (|| {
            for row in rows {
                let (primary, row) = row.map_err(QueryError::tablet)?;
                if let Some(key) = project(&primary, &row.value)? {
                    insert_backfill_key(target, &statement, unique, &key, &primary)?;
                }
            }
            Ok(())
        })();
        let end = self.storage.end_statement(tx, &statement, result.is_err());
        result?;
        end.map_err(QueryError::Transaction)?;
        drop(source);

        // Catch up while the table still accepts writes. Only changes arriving
        // during this pass or while waiting for admission remain at cutover.
        let caught_up = self
            .storage
            .snapshot(None)
            .map_err(QueryError::Transaction)?;
        self.catch_up_index(target, table, unique, &initial, &caught_up, project)?;
        drop(initial);

        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match self
                .storage
                .stage_tablet_write_revision(tx, table, revision)
            {
                Err(engine::Error::Transaction(engine::TransactionError::Outcome(TxFailure::Conflict)))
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
            .snapshot(None)
            .map_err(QueryError::Transaction)?;
        self.catch_up_index(target, table, unique, &caught_up, &cutover, project)
    }

    fn catch_up_index(
        &self,
        target: &StagedTablet<'_>,
        table: TabletId,
        unique: bool,
        earlier: &Snapshot,
        later: &Snapshot,
        project: &mut IndexKey<'_>,
    ) -> Result<(), QueryError> {
        let tx = target.transaction();
        if earlier.version() == later.version() {
            return Ok(());
        }
        let changes = later
            .committed_rows_since(earlier, table)
            .map_err(QueryError::Transaction)?;
        let before = self
            .storage
            .read(table, earlier, None)
            .map_err(QueryError::tablet)?;
        let after = self
            .storage
            .read(table, later, None)
            .map_err(QueryError::tablet)?;
        let statement = self
            .storage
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
                let mut key_at = |read: &engine::TabletRead| {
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
                        target
                            .write(&statement, Mutation::delete_row(key, Some(key), &primary))
                            .map_err(QueryError::Transaction)?;
                    }
                    if let Some(key) = new {
                        if unique {
                            unique_insertions.push((key, primary.clone()));
                        } else {
                            insert_backfill_key(target, &statement, unique, &key, &primary)?;
                        }
                    }
                }
                previous = Some(primary);
            }
            // A value may move to a different primary key within this WAL window.
            for (key, primary) in unique_insertions {
                insert_backfill_key(target, &statement, unique, &key, &primary)?;
            }
            Ok(())
        })();
        let end = self.storage.end_statement(tx, &statement, result.is_err());
        result?;
        end.map_err(QueryError::Transaction)
    }
}
