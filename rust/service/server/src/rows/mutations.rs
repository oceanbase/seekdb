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

use tablet_storage::TabletRead;
use transaction::{Mutation, Snapshot, Statement, TabletId, Transaction, WriteTarget};

use crate::instance::Database;
use crate::session::QueryError;

pub(super) struct PinnedRows {
    pub table: TabletRead,
    pub indexes: Vec<(TabletId, TabletRead)>,
}

pub(super) enum RowWrite<'a> {
    Insert {
        key: &'a [u8],
        value: &'a [u8],
    },
    Update {
        key: &'a [u8],
        before: &'a [u8],
        after: &'a [u8],
    },
    Delete {
        key: &'a [u8],
        before: &'a [u8],
    },
}

pub(super) struct IndexKeys {
    pub tablet: TabletId,
    pub unique: bool,
    pub before: Option<Vec<u8>>,
    pub after: Option<Vec<u8>>,
}

impl Database {
    pub(super) fn pin_table(
        &self,
        snapshot: &Snapshot,
        table: TabletId,
        indexes: impl IntoIterator<Item = TabletId>,
    ) -> Result<PinnedRows, QueryError> {
        let table = self
            .tablets()
            .pin_read(table, snapshot)
            .map_err(QueryError::tablet)?;
        let indexes = indexes
            .into_iter()
            .map(|tablet| {
                self.tablets()
                    .pin_read(tablet, snapshot)
                    .map(|read| (tablet, read))
                    .map_err(QueryError::tablet)
            })
            .collect::<Result<_, _>>()?;
        Ok(PinnedRows { table, indexes })
    }

    /// Stage the base row and its index changes in one statement.
    /// The caller rolls back the statement if a write or index key fails.
    pub(super) fn write_row(
        &self,
        tx: &Transaction,
        statement: &Statement,
        target: WriteTarget,
        row: RowWrite<'_>,
        indexes: impl IntoIterator<Item = Result<IndexKeys, QueryError>>,
    ) -> Result<(), QueryError> {
        let (mutation, check_absent) = match row {
            RowWrite::Insert { key, value } => (Mutation::insert(key, value), true),
            RowWrite::Update { key, before, after } => {
                (Mutation::update(key, after, before), false)
            }
            RowWrite::Delete { key, before } => {
                (Mutation::delete_row(key, Some(key), before), false)
            }
        };
        self.stage_row(tx, statement, target, mutation, check_absent)?;
        let primary = mutation.key();

        for keys in indexes {
            let keys = keys?;
            if keys.before == keys.after {
                continue;
            }
            if let Some(key) = &keys.before {
                self.stage_row(
                    tx,
                    statement,
                    keys.tablet.into(),
                    Mutation::delete_row(key, Some(key), primary),
                    false,
                )?;
            }
            if let Some(key) = &keys.after {
                let mutation = if keys.unique {
                    Mutation::insert(key, primary)
                } else {
                    Mutation::put(key, primary)
                };
                self.stage_row(tx, statement, keys.tablet.into(), mutation, keys.unique)?;
            }
        }
        Ok(())
    }

    fn stage_row(
        &self,
        tx: &Transaction,
        statement: &Statement,
        target: WriteTarget,
        mutation: Mutation<'_>,
        check_absent: bool,
    ) -> Result<(), QueryError> {
        let result = if check_absent {
            self.tablets()
                .insert_batch(
                    self.transaction_engine(),
                    tx,
                    statement,
                    target,
                    &[mutation],
                )
                .map_err(QueryError::tablet)
        } else {
            self.transaction_engine()
                .write_statement_batch(tx, statement, target, &[mutation])
                .map_err(QueryError::Transaction)
        };
        match result {
            Err(QueryError::Transaction(transaction::Error::Conflict)) => {
                // The current statement boundary and exact key are both live here.
                // A missing watch means the holder already released the lock.
                let release = self
                    .transaction_engine()
                    .watch_statement_write_blocker(tx, statement, target, &[mutation.key()])
                    .map_err(QueryError::Transaction)?;
                Err(QueryError::RowConflict(release))
            }
            result => result,
        }
    }
}
