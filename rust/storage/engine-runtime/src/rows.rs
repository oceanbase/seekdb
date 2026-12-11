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

use crate::{Error, Index, IndexKind, Instance};

pub struct PinnedRows {
    pub table: TabletRead,
    pub indexes: Vec<(TabletId, TabletRead)>,
}

#[derive(Clone, Copy)]
pub struct RowWriteTarget {
    pub(crate) target: WriteTarget,
    pub(crate) capture: Option<IndexCapture>,
}

#[derive(Clone, Copy)]
pub(crate) struct IndexCapture {
    pub base: TabletId,
    pub target: TabletId,
    pub partition: Option<u16>,
}

impl RowWriteTarget {
    pub fn write_target(self) -> WriteTarget {
        self.target
    }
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
    /// Pin the base and ordinary secondary indexes for row access.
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
            .filter(|index| matches!(&index.kind, IndexKind::Secondary { .. }))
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
        target: RowWriteTarget,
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
        self.stage_row(tx, statement, target.target, mutation, check_absent)?;
        let primary = mutation.key();

        if let Some(capture) = target.capture {
            self.capture_index_change(tx, statement, capture, primary)?;
        }

        for keys in indexes {
            let keys = keys?;
            let unique = match keys.index.kind {
                IndexKind::Secondary { unique } => unique,
                IndexKind::DocumentMapping => true,
                IndexKind::Fulltext { .. } => return Err(Error::InvalidCatalog.into()),
            };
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
                let mutation = if unique {
                    Mutation::insert(key, primary)
                } else {
                    Mutation::put(key, primary)
                };
                self.stage_row(
                    tx,
                    statement,
                    keys.index.tablet.into(),
                    mutation,
                    unique,
                )?;
            }
        }
        Ok(())
    }

    /// Stage a derived index record in the same statement as its base row.
    pub fn write_index_row(
        &self,
        tx: &Transaction,
        statement: &Statement,
        index: &Index,
        mutation: Mutation<'_>,
    ) -> Result<(), Error> {
        self.stage_row(tx, statement, index.tablet.into(), mutation, false)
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
