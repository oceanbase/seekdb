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

use engine::{Mutation, Snapshot, Statement, TabletId, Transaction, WriteTarget, TabletRead};
use native_catalog::{Error, relation::Index};
use crate::RowStore;
pub(crate) struct PinnedRows {
    pub table: TabletRead,
    pub indexes: Vec<(TabletId, TabletRead)>,
}

pub(crate) enum RowWrite<'a> {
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

pub(crate) struct IndexKeys<'a> {
    pub index: &'a Index,
    pub before: Option<Vec<u8>>,
    pub after: Option<Vec<u8>>,
}

impl RowStore {
    pub(crate) fn reserve_row_ids_in(
        &self, tx: &Transaction, tablet: TabletId, count: std::num::NonZeroU64,
        deadline: impl Into<Option<std::time::Instant>>,
    ) -> Result<std::ops::Range<u64>, Error> {
        self.engine().reserve_row_ids(tx, tablet, count, deadline.into()).map_err(Error::Tablet)
    }
    pub(crate) fn pin_table(
        &self,
        snapshot: &Snapshot,
        table: TabletId,
        indexes: &[Index],
    ) -> Result<PinnedRows, Error> {
        let table = self.engine().read(table, snapshot, None)
            .map_err(Error::Tablet)?;
        let indexes = indexes
            .iter()
            .map(|index| {
                self.engine().read(index.tablet, snapshot, None)
                    .map(|read| (index.tablet, read))
                    .map_err(Error::Tablet)
            })
            .collect::<Result<_, _>>()?;
        Ok(PinnedRows { table, indexes })
    }

    /// Stage the base row and its index changes in one statement.
    /// The caller rolls back the statement if a write or index key fails.
    pub(crate) fn write_heap_row<'index, E>(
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
        let mutation = match row {
            RowWrite::Insert { key, value } => Mutation::insert(key, value),
            RowWrite::Update { key, before, after } => {
                Mutation::update(key, after, before)
            }
            RowWrite::Delete { key, before } => {
                Mutation::delete_row(key, Some(key), before)
            }
        };
        self.stage_heap_row(tx, statement, target, mutation)?;
        let primary = mutation.key();

        for keys in indexes {
            let keys = keys?;
            if keys.before == keys.after {
                continue;
            }
            if let Some(key) = &keys.before {
                self.stage_heap_row(
                    tx,
                    statement,
                    keys.index.tablet.into(),
                    Mutation::delete_row(key, Some(key), primary),
                )?;
            }
            if let Some(key) = &keys.after {
                let mutation = if keys.index.unique {
                    Mutation::insert(key, primary)
                } else {
                    Mutation::put(key, primary)
                };
                self.stage_heap_row(
                    tx,
                    statement,
                    keys.index.tablet.into(),
                    mutation,
                )?;
            }
        }
        Ok(())
    }

    fn stage_heap_row(&self, tx: &Transaction, statement: &Statement, target: WriteTarget, mutation: Mutation<'_>) -> Result<(), Error> {
        self.engine().write_or_watch(tx, statement, target, mutation).map_err(|e| match e {
            engine::WriteError::Tablet(e) => Error::Tablet(e),
            engine::WriteError::Conflict(release) => Error::RowConflict(release),
        })
    }
}
