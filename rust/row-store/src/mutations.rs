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

use storage_row::{Mutation, StatementWrite, TabletId, WriteFailure, WriteTarget};

use row_format::row_key;
use super::{Error, LeafStorage};
use values::ScalarValue;

/// All base and index changes, including rewrites, share the caller's statement.
#[derive(Clone, Copy)]
pub struct RowWriter<'a, W> {
    actor: Option<&'a str>,
    writes: W,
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
    brin: bool,
    tablet: TabletId,
    unique: bool,
    before: Option<storage_row::IndexRow>,
    after: Option<storage_row::IndexRow>,
}

impl<'a, W: StatementWrite> RowWriter<'a, W> {
    pub fn new(writes: W) -> Self {
        Self { writes, actor: None }
    }

    // Normal DML runs as the invoking role. DDL backfills use the table owner.
    pub fn as_role(mut self, actor: &'a str) -> Self {
        self.actor = Some(actor);
        self
    }

    pub fn statement(&self) -> &W {
        &self.writes
    }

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
            if keys.brin {
                // An absent summary forces a recheck of the entire range.
                let key = row_format::brin::range_id(primary)?.to_be_bytes();
                self.stage_row(keys.tablet.into(), Mutation::delete_storage_key(&key))?;
                continue;
            }
            if let (Some(old), Some(new)) = (&keys.before, &keys.after) {
                if old.key == new.key {
                    self.stage_row(keys.tablet.into(),
                        Mutation::update(&new.key, new.value_or(primary), old.value_or(primary)))?;
                    continue;
                }
            }
            if let Some(old) = &keys.before {
                self.stage_row(
                    keys.tablet.into(),
                    Mutation::delete_row(&old.key, Some(&old.key), old.value_or(primary)),
                )?;
            }
            if let Some(new) = &keys.after {
                let mutation = if keys.unique {
                    Mutation::insert(&new.key, new.value_or(primary))
                } else {
                    Mutation::put(&new.key, new.value_or(primary))
                };
                self.stage_row(keys.tablet.into(), mutation)?;
            }
        }
        Ok(())
    }

    fn stage_row(&self, target: WriteTarget, mutation: Mutation<'_>) -> Result<(), Error> {
        self.writes.write(target, mutation).map_err(|error| match error {
            WriteFailure::DuplicateKey => Error::DuplicateKey { tablet: target.tablet },
            WriteFailure::Storage(error) => Error::Engine(error),
        })
    }
}

fn index_keys<'a>(
    actor: Option<&'a str>,
    table: &'a LeafStorage,
    primary: &'a [u8],
    before: Option<&'a [ScalarValue]>,
    after: Option<&'a [ScalarValue]>,
) -> impl Iterator<Item = Result<IndexKeys, Error>> + 'a {
    table.indexes.iter().map(move |index| {
        let encode = |row| {
            index.entry_as(&table.codec, primary, row, actor)
        };
        Ok(IndexKeys {
            brin: index.encoding == row_format::IndexEncoding::Brin,
            tablet: index.tablet,
            unique: index.unique,
            before: before.map(encode).transpose()?.flatten(),
            after: after.map(encode).transpose()?.flatten(),
        })
    })
}

impl<W: storage_row::StatementWrite> RowWriter<'_, W> {
    /// Populate only newly attached indexes without updating the base row.
    pub fn backfill_indexes(
        &self,
        table: &LeafStorage,
        first: usize,
        row: &[ScalarValue],
    ) -> Result<(), Error> {
        let primary = row_key(&table.codec, row)?;
        for index in table.indexes.get(first..).ok_or(Error::InvalidRow)? {
            if index.encoding == row_format::IndexEncoding::Brin { continue; }
            if let Some(entry) = index.entry(&table.codec, &primary, row)? {
                let value = entry.value_or(&primary);
                let mutation = if index.unique {
                    Mutation::insert(&entry.key, value)
                } else {
                    Mutation::put(&entry.key, value)
                };
                self.stage_row(index.tablet.into(), mutation)?;
            }
        }
        Ok(())
    }

    pub fn insert(&self, table: &LeafStorage, row: &[ScalarValue]) -> Result<(), Error> {
        let mut physical;
        let row =
            if table.codec.columns().first().is_some_and(|c| {
                c.id == 1 && c.visibility == catalog_types::ColumnVisibility::Hidden
            }) {
                let id = self.writes.reserve_row_id(table.base.tablet).map_err(Error::Engine)?;
                physical = row.to_vec();
                *physical.first_mut().ok_or(Error::InvalidRow)? =
                    ScalarValue::bigint(id.try_into().map_err(|_| Error::InvalidRow)?);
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
            index_keys(self.actor, table, &key, None, Some(row)),
        )
    }

    pub fn delete(&self, table: &LeafStorage, row: &[ScalarValue]) -> Result<(), Error> {
        let key = row_key(&table.codec, row)?;
        let old = table.codec.encode_before(row)?;
        self.write_row(
            table.base,
            RowWrite::Delete {
                key: &key,
                before: &old,
            },
            index_keys(self.actor, table, &key, Some(row), None),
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
        let old = table.codec.encode_before(before)?;
        let new = table.codec.encode(after, Some(assigned))?;
        self.write_row(
            table.base,
            RowWrite::Update {
                key: &key,
                before: &old,
                after: &new,
            },
            index_keys(self.actor, table, &key, Some(before), Some(after)),
        )
    }
}
