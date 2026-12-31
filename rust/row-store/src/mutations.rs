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
pub struct RowWriter<'a, W> {
    actor: Option<&'a str>,
    calls: Option<&'a crate::RowCall<'a>>,
    writes: W,
    preserve_locator: bool,
    // An unconsumed suffix belongs to this statement. Never clone a lease.
    reserved: std::cell::Cell<(u64, u64, u64)>,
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
    encoding: crate::IndexEncoding,
    tablet: TabletId,
    unique: bool,
    write_only: bool,
    before: storage_row::IndexRows,
    after: storage_row::IndexRows,
}

impl<'a, W: StatementWrite> RowWriter<'a, W> {
    pub fn new(writes: W) -> Self {
        Self {
            writes,
            actor: None,
            calls: None,
            preserve_locator: false,
            reserved: std::cell::Cell::default(),
        }
    }

    pub fn preserving_locator(mut self) -> Self {
        self.preserve_locator = true;
        self
    }

    // Normal DML runs as the invoking role. DDL backfills use the table owner.
    pub fn as_role(mut self, actor: &'a str) -> Self {
        self.actor = Some(actor);
        self
    }

    pub fn with_calls(mut self, calls: Option<&'a crate::RowCall<'a>>) -> Self {
        self.calls = calls;
        self
    }

    pub fn statement(&self) -> &W {
        &self.writes
    }

    pub fn reserve_hidden_ids(&mut self, tablet: TabletId, rows: usize) -> Result<(), Error> {
        if rows > 1 {
            let count = std::num::NonZeroU64::new(rows as u64).ok_or(Error::InvalidRow)?;
            let ids = self.writes.reserve_row_ids(tablet, count).map_err(Error::Engine)?;
            self.reserved.set((tablet.0, ids.start, ids.end));
        }
        Ok(())
    }

    fn next_hidden_id(&self, tablet: TabletId) -> error::Result<u64> {
        let (target, next, end) = self.reserved.get();
        if next == end || target != tablet.0 { return self.writes.reserve_row_id(tablet); }
        self.reserved.set((target, next + 1, end));
        Ok(next)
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
            self.check_exclusion(keys.tablet, keys.encoding, &keys.after, primary)?;
            // Merge ordered keys so that common postings never get deleted
            // and reinserted. Covering payloads can change at a stable key.
            let (mut before, mut after) = (keys.before.as_slice(), keys.after.as_slice());
            while !before.is_empty() || !after.is_empty() {
                let mutation = match (before, after) {
                    ([old, rest @ ..], [new, next @ ..]) if old.key == new.key => {
                        (before, after) = (rest, next);
                        if old.value == new.value {
                            continue;
                        }
                        Mutation::update(&new.key, new.value_or(primary), old.value_or(primary))
                    }
                    ([old, rest @ ..], _) if after.first().is_none_or(|new| old.key < new.key) => {
                        before = rest;
                        Mutation::delete_row(&old.key, Some(&old.key), old.value_or(primary))
                    }
                    (_, [new, rest @ ..]) => {
                        after = rest;
                        if keys.unique {
                            Mutation::insert(&new.key, new.value_or(primary))
                        } else {
                            Mutation::put(&new.key, new.value_or(primary))
                        }
                    }
                    _ => unreachable!(),
                };
                if keys.write_only {
                    self.writes.write_projection(keys.tablet, keys.unique, mutation)
                        .map_err(|error| write_error(keys.tablet, error))?;
                } else {
                    self.stage_row(keys.tablet.into(), mutation)?;
                }
            }
        }
        Ok(())
    }

    fn check_exclusion(
        &self, tablet: TabletId, encoding: crate::IndexEncoding,
        entries: &[storage_row::IndexRow], primary: &[u8],
    ) -> Result<(), Error> {
        let crate::IndexEncoding::ExclusionOps(ops) = encoding else { return Ok(()) };
        let mut existing = None;
        self.writes.check_index(tablet, &mut |key| {
            if ops.split_key(key).ok_or(Error::InvalidRow)?.1 == primary {
                return Ok(false);
            }
            let Some(row) = entries.first() else { return Ok(false) };
            if !ops.conflicts(&row.key, key).ok_or(Error::InvalidRow)? {
                return Ok(false);
            }
            existing = ops.decode(&row.key).zip(ops.decode(key));
            Ok(true)
        }).map_err(|error| match error {
            WriteFailure::DuplicateKey => existing.map_or(Error::InvalidRow, |(attempted, existing)| {
                Error::ExclusionConflict { tablet, attempted, existing }
            }),
            WriteFailure::Storage(error) => Error::Engine(error),
        })
    }

    fn stage_row(&self, target: WriteTarget, mutation: Mutation<'_>) -> Result<(), Error> {
        self.writes.write(target, mutation).map_err(|error| write_error(target.tablet, error))
    }
}

fn write_error(tablet: TabletId, error: WriteFailure) -> Error {
    match error {
        WriteFailure::DuplicateKey => Error::DuplicateKey { tablet },
        WriteFailure::Storage(error) => Error::Engine(error),
    }
}

fn index_keys<'a>(
    writes: &'a impl StatementWrite,
    actor: Option<&'a str>,
    calls: Option<&'a crate::RowCall<'a>>,
    table: &'a LeafStorage,
    primary: &'a [u8],
    before: Option<&'a [ScalarValue]>,
    after: Option<&'a [ScalarValue]>,
    notice: Option<&'a dyn Fn(String)>,
    arbiters: &'a [TabletId],
    assigned: Option<&'a [u64]>,
) -> impl Iterator<Item = Result<IndexKeys, Error>> + 'a {
    // ON CONFLICT must decide its nominated constraint before an unrelated
    // duplicate can abort the statement. Keep catalog order within each
    // group, and use the same transactional writes as an ordinary insert.
    let preferred = table.indexes.iter().take(if arbiters.is_empty() { 0 } else { table.indexes.len() })
        .filter(move |index| arbiters.contains(&index.tablet));
    let others = table.indexes.iter().filter(move |index| !arbiters.contains(&index.tablet));
    // Stable primary bytes mean that unassigned ordinary columns have
    // identical postings, including any covering image. Expressions and
    // partial indexes may depend on columns outside their visible key.
    let readable = preferred.chain(others).map(|index| (index, false));
    let write_only = table.write_only.iter().map(|index| (index, true));
    readable.chain(write_only).filter(move |(index, _)| {
        let Some(ids) = assigned else { return true };
        if table.codec.has_virtual_columns() || index.predicate.is_some() { return true; }
        if index.parts.is_empty() {
            return index.column == 0 || ids.contains(&index.column);
        }
        index.parts.iter().any(|part| match part {
            crate::KeyPart::Column(slot, _) | crate::KeyPart::RecordImage(slot, _) =>
                ids.contains(&table.codec.columns()[*slot].id),
            crate::KeyPart::Included(id) => ids.contains(id),
            crate::KeyPart::Expression(..) | crate::KeyPart::Record(..) => true,
        })
    }).map(move |(index, write_only)| {
        let encode = |row, old| match index.entries_as(&table.codec, primary, row, notice, actor, calls) {
            // A bad historical row may itself be the reason for REINDEX.
            // Allow deletes and repairs even if the old key cannot be computed.
            Err(_) if write_only && (old || writes.defer_projection_error(index.tablet).map_err(Error::Engine)?) =>
                Ok(storage_row::IndexRows::new()),
            result => result,
        };
        Ok(IndexKeys {
            encoding: index.encoding,
            tablet: index.tablet,
            unique: index.unique,
            write_only,
            before: before.map(|row| encode(row, true)).transpose()?.unwrap_or_default(),
            after: after.map(|row| encode(row, false)).transpose()?.unwrap_or_default(),
        })
    })
}

#[derive(Default)]
struct InsertOptions<'a> {
    rewrite: bool,
    notice: Option<&'a dyn Fn(String)>,
    temporary_id: Option<&'a dyn Fn(u64) -> error::Result<u64>>,
    arbiters: &'a [TabletId],
    calls: Option<&'a crate::RowCall<'a>>,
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
            let entries = index.entries_as(&table.codec, &primary, row, None, self.actor, self.calls)?;
            self.check_exclusion(index.tablet, index.encoding, &entries, &primary)?;
            for entry in entries {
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
        self.insert_row(table, row, InsertOptions::default()).map(drop)
    }

    pub fn insert_returning_key(
        &self,
        table: &LeafStorage,
        row: &[ScalarValue],
        temporary_id: Option<&dyn Fn(u64) -> error::Result<u64>>,
        calls: Option<&crate::RowCall<'_>>,
    ) -> Result<storage_row::RowKey, Error> {
        self.insert_row(table, row, InsertOptions { temporary_id, calls, ..Default::default() })
    }

    pub fn insert_with_arbiters(
        &self,
        table: &LeafStorage,
        row: &[ScalarValue],
        temporary_id: Option<&dyn Fn(u64) -> error::Result<u64>>,
        arbiters: &[TabletId],
        calls: Option<&crate::RowCall<'_>>,
    ) -> Result<storage_row::RowKey, Error> {
        self.insert_row(table, row, InsertOptions { temporary_id, arbiters, calls, ..Default::default() })
    }

    pub fn insert_rewritten(&self, table: &LeafStorage, row: &[ScalarValue]) -> Result<(), Error> {
        self.insert_rewritten_with_notice(table, row, None)
    }

    pub fn insert_rewritten_with_notice(
        &self, table: &LeafStorage, row: &[ScalarValue], notice: Option<&dyn Fn(String)>,
    ) -> Result<(), Error> {
        self.insert_row(table, row, InsertOptions { rewrite: true, notice, ..Default::default() }).map(drop)
    }

    fn insert_row(
        &self,
        table: &LeafStorage,
        row: &[ScalarValue],
        options: InsertOptions<'_>,
    ) -> Result<storage_row::RowKey, Error> {
        let InsertOptions { rewrite, notice, temporary_id, arbiters, calls } = options;
        let physical = if !(rewrite && self.preserve_locator)
            && table.codec.columns().first().is_some_and(|c| {
                c.id == 1 && c.visibility == catalog_types::ColumnVisibility::Hidden
            }) {
                let id = if let Some(allocate) = temporary_id {
                    self.writes.reserve_temporary_row_id(table.base.tablet).and_then(allocate)
                } else {
                    self.next_hidden_id(table.base.tablet)
                }.map_err(Error::Engine)?;
                let mut values = row.to_vec();
                *values.first_mut().ok_or(Error::InvalidRow)? =
                    ScalarValue::bigint(id.try_into().map_err(|_| Error::InvalidRow)?);
                Some(values)
            } else {
                None
            };
        let row = physical.as_deref().unwrap_or(row);
        let writer = self.writes.writer_xid();
        let value = if rewrite {
            table.codec.encode_rewrite(row, writer)?
        } else {
            table.codec.encode(row, None, writer)?
        };
        let key = row_key(&table.codec, row)?;
        self.write_row(
            table.base,
            RowWrite::Insert {
                key: &key,
                value: &value,
            },
            index_keys(&self.writes, self.actor, calls.or(self.calls), table, &key, None, Some(row), notice, arbiters, None),
        )?;
        Ok(key)
    }

    pub fn delete(
        &self,
        table: &LeafStorage,
        row: &[ScalarValue],
        calls: Option<&crate::RowCall<'_>>,
    ) -> Result<(), Error> {
        let key = row_key(&table.codec, row)?;
        let old = table.codec.encode_before(row)?;
        self.write_row(
            table.base,
            RowWrite::Delete {
                key: &key,
                before: &old,
            },
            index_keys(&self.writes, self.actor, calls.or(self.calls), table, &key, Some(row), None, None, &[], None),
        )
    }

    /// MVCC versions share the same physical key, including in temporary tables.
    pub fn update(
        &self,
        table: &LeafStorage,
        before: &[ScalarValue],
        after: &[ScalarValue],
        assigned: &[u64],
        calls: Option<&crate::RowCall<'_>>,
    ) -> Result<storage_row::RowKey, Error> {
        let key = row_key(&table.codec, before)?;
        if before.len() != after.len()
            || table.codec.primary_slots().iter().any(|&s| before.get(s) != after.get(s))
                && row_key(&table.codec, after)? != key
            || before
                .iter()
                .zip(after)
                .zip(table.codec.columns())
                .any(|((old, new), c)| old != new && !assigned.contains(&c.id))
        {
            return Err(Error::InvalidRow);
        }
        let old = table.codec.encode_before(before)?;
        let new = table.codec.encode(after, Some(assigned), self.writes.writer_xid())?;
        self.write_row(
            table.base,
            RowWrite::Update {
                key: &key,
                before: &old,
                after: &new,
            },
            index_keys(&self.writes, self.actor, calls.or(self.calls), table, &key, Some(before), Some(after), None, &[], Some(assigned)),
        )?;
        Ok(key)
    }
}
