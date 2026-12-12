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

use crate::{Error, Index, Instance};

pub struct PinnedRows {
    pub table: TabletRead,
    pub indexes: Vec<(TabletId, TabletRead)>,
}

pub enum RowWrite<'a> {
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

pub struct IndexKeys<'a> {
    pub index: &'a Index,
    pub before: Option<Vec<u8>>,
    pub after: Option<Vec<u8>>,
}

impl Instance {
    pub fn reserve_row_ids_in(
        &self, tx: &Transaction, tablet: TabletId, count: std::num::NonZeroU64,
        deadline: impl Into<Option<std::time::Instant>>,
    ) -> Result<std::ops::Range<u64>, Error> {
        match self.reserve_row_ids(tablet, count, deadline) {
            Err(error @ Error::Tablet(tablet_storage::Error::UnregisteredTablet(_))) => {
                self.engine.reserve_pending_sequence(tx, tablet, count)
                    .map_err(Error::Transaction)?.ok_or(error)
            }
            result => result,
        }
    }

    pub fn reserve_row_ids(
        &self, tablet: TabletId, count: std::num::NonZeroU64, deadline: impl Into<Option<std::time::Instant>>,
    ) -> Result<std::ops::Range<u64>, Error> {
        self.tablets.reserve_sequence(&self.engine, tablet, count, deadline).map_err(Error::Tablet)
    }

    pub fn pin_table(
        &self,
        snapshot: &Snapshot,
        table: TabletId,
        indexes: &[Index],
    ) -> Result<PinnedRows, Error> {
        let table = self
            .tablets
            .pin_read(table, snapshot)
            .map_err(Error::Tablet)?;
        let indexes = indexes
            .iter()
            .map(|index| {
                self.tablets
                    .pin_read(index.tablet, snapshot)
                    .map(|read| (index.tablet, read))
                    .map_err(Error::Tablet)
            })
            .collect::<Result<_, _>>()?;
        Ok(PinnedRows { table, indexes })
    }

    /// Stage the base row and its index changes in one statement.
    /// The caller rolls back the statement if a write or index key fails.
    pub fn write_row<'index, E>(
        &self,
        tx: &Transaction,
        statement: &Statement,
        target: WriteTarget,
        row: RowWrite<'_>,
        indexes: impl IntoIterator<Item = Result<IndexKeys<'index>, E>>,
    ) -> Result<(), E>
    where
        E: From<Error>,
    {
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
                    keys.index.tablet.into(),
                    Mutation::delete_row(key, Some(key), primary),
                    false,
                )?;
            }
            if let Some(key) = &keys.after {
                let mutation = if keys.index.unique {
                    Mutation::insert(key, primary)
                } else {
                    Mutation::put(key, primary)
                };
                self.stage_row(
                    tx,
                    statement,
                    keys.index.tablet.into(),
                    mutation,
                    keys.index.unique,
                )?;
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
    ) -> Result<(), Error> {
        let result = if check_absent {
            self.tablets
                .insert_batch(&self.engine, tx, statement, target, &[mutation])
                .map_err(Error::Tablet)
        } else {
            self.engine
                .write_statement_batch(tx, statement, target, &[mutation])
                .map_err(Error::Transaction)
        };
        match result {
            Err(Error::Transaction(transaction::Error::Conflict)
                | Error::Tablet(tablet_storage::Error::Transaction(transaction::Error::Conflict))) => {
                // The current statement boundary and exact key are both live here.
                // A missing watch means the holder already released the lock.
                let release = self.engine.watch_statement_write_blocker(
                    tx, statement, target, &[mutation.key()],
                ).map_err(Error::Transaction)?;
                Err(Error::RowConflict(release))
            }
            result => result,
        }
    }
}
