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

use super::Ddl;

type IndexKey<'a> = dyn FnMut(&[u8], &[u8]) -> error::Result<Option<Vec<u8>>> + 'a;

fn insert_backfill_key(
    target: &StagedTablet<'_>,
    statement: &Statement,
    unique: bool,
    key: &[u8],
    primary: &[u8],
) -> error::Result<()> {
    let mutation = if unique {
        Mutation::insert(key, primary)
    } else {
        Mutation::put(key, primary)
    };
    target
        .write(statement, mutation)
        .map_err(error::Error::from)
}

impl Ddl<'_> {
    pub(super) fn backfill_index(
        &self,
        target: &StagedTablet<'_>,
        table: TabletId,
        revision: NonZeroU64,
        unique: bool,
        project: &mut IndexKey<'_>,
    ) -> error::Result<()> {
        let tx = target.transaction();
        let initial = self.storage.snapshot(None)?;
        let source = self.storage.read(table, &initial, None)?;
        let rows = source.scan(ScanRange {
            lower: Unbounded,
            upper: Unbounded,
            reverse: false,
            limit: usize::MAX,
        })?;
        let statement = self.storage.begin_statement(tx)?;
        let result: error::Result<()> = (|| {
            for row in rows {
                let (primary, row) = row?;
                if let Some(key) = project(&primary, &row.value)? {
                    insert_backfill_key(target, &statement, unique, &key, &primary)?;
                }
            }
            Ok(())
        })();
        let end = self.storage.end_statement(tx, &statement, result.is_err());
        result?;
        end?;
        drop(source);

        // Catch up while the table still accepts writes. Only changes arriving
        // during this pass or while waiting for admission remain at cutover.
        let caught_up = self.storage.snapshot(None)?;
        self.catch_up_index(target, table, unique, &initial, &caught_up, project)?;
        drop(initial);

        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match self
                .storage
                .stage_tablet_write_revision(tx, table, revision)
                .map_err(error::Error::from)
            {
                Err(error)
                    if engine::transaction_failure(&error) == Some(TxFailure::Conflict)
                        && Instant::now() < deadline =>
                {
                    std::thread::sleep(Duration::from_millis(2));
                }
                result => {
                    result?;
                    break;
                }
            }
        }
        let cutover = self.storage.snapshot(None)?;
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
    ) -> error::Result<()> {
        let tx = target.transaction();
        if earlier.version() == later.version() {
            return Ok(());
        }
        let changes = later.committed_rows_since(earlier, table)?;
        let before = self.storage.read(table, earlier, None)?;
        let after = self.storage.read(table, later, None)?;
        let statement = self.storage.begin_statement(tx)?;
        let result: error::Result<()> = (|| {
            let mut previous = None;
            let mut unique_insertions = Vec::new();
            for change in changes {
                let primary = change?.key;
                if previous.as_ref() == Some(&primary) {
                    continue;
                }
                let mut key_at = |read: &engine::TabletRead| {
                    read.get_many(&[&primary])?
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
                        target.write(&statement, Mutation::delete_row(key, Some(key), &primary))?;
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
        end.map_err(error::Error::from)
    }
}
