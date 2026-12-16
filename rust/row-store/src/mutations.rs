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

use engine::{Mutation, Statement, TabletId, Transaction, WriteTarget};
use error::transaction::Failure as TxFailure;

use super::codec::row_key;
use super::{Error, LeafStorage};
use values::ScalarValue;

/// All base and index changes, including rewrites, share the caller's statement.
pub struct RowWriter<'a> {
    pub engine: &'a engine::StorageEngine,
    pub tx: &'a Transaction,
    pub statement: &'a Statement,
}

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

impl RowWriter<'_> {
    /// Stage the base row and its index changes in one statement.
    /// The caller rolls back the statement if a write or index key fails.
    fn write_row(
        &self,
        target: WriteTarget,
        row: RowWrite<'_>,
        indexes: impl IntoIterator<Item = Result<IndexKeys, Error>>,
    ) -> Result<(), Error> {
        let mutation = match row {
            RowWrite::Insert { key, value } => Mutation::insert(key, value),
            RowWrite::Update { key, before, after } => Mutation::update_columns(key, after, before),
            RowWrite::Delete { key, before } => Mutation::delete_row(key, Some(key), before),
        };
        self.stage_row(target, mutation)?;
        let primary = mutation.key();

        for keys in indexes {
            let keys = keys?;
            if keys.before == keys.after {
                continue;
            }
            if let Some(key) = &keys.before {
                self.stage_row(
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
                self.stage_row(keys.tablet.into(), mutation)?;
            }
        }
        Ok(())
    }

    fn stage_row(&self, target: WriteTarget, mutation: Mutation<'_>) -> Result<(), Error> {
        self.engine
            .write_or_watch(self.tx, self.statement, target, mutation)
            .map_err(|error| match error {
                engine::WriteError::Conflict(watch) => {
                    Error::Engine(engine::RowConflict(watch).into())
                }
                engine::WriteError::Tablet(engine::TabletError::Transaction(
                    engine::TransactionError::Outcome(TxFailure::DuplicateKey { .. }),
                )) => Error::DuplicateKey {
                    tablet: target.tablet,
                },
                engine::WriteError::Tablet(error) => error.into(),
            })
    }
}

fn index_keys<'a>(
    table: &'a LeafStorage,
    primary: &'a [u8],
    before: Option<&'a [ScalarValue]>,
    after: Option<&'a [ScalarValue]>,
) -> impl Iterator<Item = Result<IndexKeys, Error>> + 'a {
    table.indexes.iter().map(move |index| {
        let encode = |row| {
            table
                .codec
                .index_key(index.column, index.unique, primary, row)
        };
        Ok(IndexKeys {
            tablet: index.tablet,
            unique: index.unique,
            before: before.map(encode).transpose()?.flatten(),
            after: after.map(encode).transpose()?.flatten(),
        })
    })
}

impl RowWriter<'_> {
    /// Project by stable column ID. Dropping the key can replace a visible
    /// column with a hidden locator without changing the row width.
    pub fn rewrite_rows(
        &self,
        source: &super::RowCodec,
        read: &engine::TabletRead,
        dest: &LeafStorage,
    ) -> Result<(), Error> {
        let columns = source.columns();
        let slots = dest
            .codec
            .columns()
            .iter()
            .map(|target| {
                if target.visibility == catalog_types::ColumnVisibility::Hidden {
                    // insert reserves the locator from the new tablet's sequence.
                    Ok(None)
                } else {
                    columns
                        .iter()
                        .position(|c| c.id == target.id)
                        .map(Some)
                        .ok_or(Error::InvalidRow)
                }
            })
            .collect::<Result<Vec<_>, Error>>()?;
        let unchanged = slots.iter().copied().eq((0..columns.len()).map(Some));
        let mut values = Vec::new();
        let mut cursor = source.scan(read, None, None)?;
        while let Some(row) = cursor.advance()? {
            let projected = if unchanged {
                row.values()
            } else {
                values.clear();
                values.extend(
                    slots
                        .iter()
                        .map(|slot| slot.map_or_else(|| ScalarValue::null(sql_types::Oid::INT8.sql_type()), |i| row.values()[i].clone())),
                );
                &values
            };
            self.insert(dest, projected)?;
            engine::catalog_step("rewrite");
        }
        Ok(())
    }

    pub fn insert(&self, table: &LeafStorage, row: &[ScalarValue]) -> Result<(), Error> {
        let mut physical;
        let row =
            if table.codec.columns().first().is_some_and(|c| {
                c.id == 1 && c.visibility == catalog_types::ColumnVisibility::Hidden
            }) {
                let range = self.engine.reserve_row_ids(
                    self.tx,
                    table.base.tablet,
                    std::num::NonZeroU64::MIN,
                    self.tx.deadline(),
                )?;
                physical = row.to_vec();
                *physical.first_mut().ok_or(Error::InvalidRow)? =
                    ScalarValue::bigint(range.start.try_into().map_err(|_| Error::InvalidRow)?);
                &physical[..]
            } else {
                row
            };
        let key = row_key(&table.codec, row)?;
        let value = table.codec.encode(row, None)?;
        self.write_row(
            table.base,
            RowWrite::Insert {
                key: &key,
                value: &value,
            },
            index_keys(table, &key, None, Some(row)),
        )
    }

    pub fn delete(&self, table: &LeafStorage, row: &[ScalarValue]) -> Result<(), Error> {
        let key = row_key(&table.codec, row)?;
        let old = table.codec.encode(row, None)?;
        self.write_row(
            table.base,
            RowWrite::Delete {
                key: &key,
                before: &old,
            },
            index_keys(table, &key, Some(row), None),
        )
    }

    pub fn update(
        &self,
        table: &LeafStorage,
        before: &[ScalarValue],
        after: &[ScalarValue],
        assigned: &[u64],
    ) -> Result<(), Error> {
        let key = row_key(&table.codec, before)?;
        if before.len() != after.len()
            || before.get(table.codec.primary_slot()) != after.get(table.codec.primary_slot())
            || before
                .iter()
                .zip(after)
                .zip(table.codec.columns())
                .any(|((old, new), c)| old != new && !assigned.contains(&c.id))
        {
            return Err(Error::InvalidRow);
        }
        let old = table.codec.encode(before, None)?;
        let new = table.codec.encode(after, Some(assigned))?;
        self.write_row(
            table.base,
            RowWrite::Update {
                key: &key,
                before: &old,
                after: &new,
            },
            index_keys(table, &key, Some(before), Some(after)),
        )
    }
}
