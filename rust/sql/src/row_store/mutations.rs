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
use engine::{Mutation, Statement, TabletId, Transaction, WriteTarget};

use super::table::row_key;
use super::{Error, RowStore, Table};
use row_data::Value;

enum RowWrite<'a> {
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

struct IndexKeys {
    tablet: TabletId,
    unique: bool,
    before: Option<Vec<u8>>,
    after: Option<Vec<u8>>,
}

impl RowStore {
    /// Stage the base row and its index changes in one statement.
    /// The caller rolls back the statement if a write or index key fails.
    fn write_row(
        &self,
        tx: &Transaction,
        statement: &Statement,
        target: WriteTarget,
        row: RowWrite<'_>,
        indexes: impl IntoIterator<Item = Result<IndexKeys, Error>>,
    ) -> Result<(), Error> {
        let mutation = match row {
            RowWrite::Insert { key, value } => Mutation::insert(key, value),
            RowWrite::Update { key, before, after } => {
                Mutation::update_columns(key, after, before)
            }
            RowWrite::Delete { key, before } => {
                Mutation::delete_row(key, Some(key), before)
            }
        };
        self.stage_row(tx, statement, target, mutation)?;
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
                )?;
            }
            if let Some(key) = &keys.after {
                let mutation = if keys.unique {
                    Mutation::insert(key, primary)
                } else {
                    Mutation::put(key, primary)
                };
                self.stage_row(tx, statement, keys.tablet.into(), mutation)?;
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
    ) -> Result<(), Error> {
        self.0.write_or_watch(tx, statement, target, mutation)
            .map_err(|error| match error {
                engine::WriteError::Tablet(engine::TabletError::Transaction(
                    engine::TransactionError::Outcome(TxFailure::DuplicateKey { .. }),
                )) => Error::DuplicateKey { tablet: target.tablet },
                engine::WriteError::Tablet(error) => error.into(),
                engine::WriteError::Conflict(release) => Error::RowConflict(release),
            })
    }
}

fn index_keys<'a>(
    table: &'a Table,
    primary: &'a [u8],
    before: Option<&'a [Value]>,
    after: Option<&'a [Value]>,
) -> impl Iterator<Item = Result<IndexKeys, Error>> + 'a {
    table.indexes.iter().map(move |index| {
        let encode = |row| table.index_key(index.column, index.unique, primary, row);
        Ok(IndexKeys {
            tablet: index.tablet,
            unique: index.unique,
            before: before.map(encode).transpose()?.flatten(),
            after: after.map(encode).transpose()?.flatten(),
        })
    })
}

impl RowStore {
    pub(crate) fn insert(
        &self,
        tx: &Transaction,
        statement: &Statement,
        table: &Table,
        row: &[Value],
    ) -> Result<(), Error> {
        let value = table.encode(row, None)?;
        let key = row_key(row)?;
        self.write_row(
            tx,
            statement,
            table.write_target,
            RowWrite::Insert {
                key: &key,
                value: &value,
            },
            index_keys(table, &key, None, Some(row)),
        )
    }

    pub(crate) fn delete(
        &self,
        tx: &Transaction,
        statement: &Statement,
        table: &Table,
        row: &[Value],
    ) -> Result<(), Error> {
        let key = row_key(row)?;
        let old = table.encode(row, None)?;
        self.write_row(
            tx,
            statement,
            table.write_target,
            RowWrite::Delete {
                key: &key,
                before: &old,
            },
            index_keys(table, &key, Some(row), None),
        )
    }

    pub(crate) fn update(
        &self,
        tx: &Transaction,
        statement: &Statement,
        table: &Table,
        before: &[Value],
        after: &[Value],
        assigned: &[u64],
    ) -> Result<(), Error> {
        let key = row_key(before)?;
        if before.len() != after.len()
            || before.first() != after.first()
            || before
                .iter()
                .zip(after)
                .zip(table.columns())
                .any(|((old, new), c)| old != new && !assigned.contains(&c.id))
        {
            return Err(Error::InvalidRow);
        }
        let old = table.encode(before, None)?;
        let new = table.encode(after, Some(assigned))?;
        self.write_row(
            tx,
            statement,
            table.write_target,
            RowWrite::Update {
                key: &key,
                before: &old,
                after: &new,
            },
            index_keys(table, &key, Some(before), Some(after)),
        )
    }
}
