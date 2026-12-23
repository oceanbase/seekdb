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
    encoding: crate::IndexEncoding,
    tablet: TabletId,
    unique: bool,
    before: storage_row::IndexRows,
    after: storage_row::IndexRows,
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
            if keys.encoding == row_format::IndexEncoding::Brin {
                // An absent summary forces a recheck of the entire range.
                let key = row_format::brin::range_id(primary)?.to_be_bytes();
                self.stage_row(keys.tablet.into(), Mutation::delete_storage_key(&key))?;
                continue;
            }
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
                self.stage_row(keys.tablet.into(), mutation)?;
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
    notice: Option<&'a dyn Fn(String)>,
    arbiters: &'a [TabletId],
) -> impl Iterator<Item = Result<IndexKeys, Error>> + 'a {
    // ON CONFLICT must decide its nominated constraint before an unrelated
    // duplicate can abort the statement. Keep catalog order within each
    // group, and use the same transactional writes as an ordinary insert.
    let preferred = table.indexes.iter().take(if arbiters.is_empty() { 0 } else { table.indexes.len() })
        .filter(move |index| arbiters.contains(&index.tablet));
    let others = table.indexes.iter().filter(move |index| !arbiters.contains(&index.tablet));
    preferred.chain(others).map(move |index| {
        let encode = |row| {
            index.entries_as(&table.codec, primary, row, notice, actor)
        };
        Ok(IndexKeys {
            encoding: index.encoding,
            tablet: index.tablet,
            unique: index.unique,
            before: before.map(encode).transpose()?.unwrap_or_default(),
            after: after.map(encode).transpose()?.unwrap_or_default(),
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
            let entries = index.entries(&table.codec, &primary, row)?;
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
        self.insert_row(table, row, false, None, None, &[]).map(drop)
    }

    pub fn insert_returning_key(
        &self, table: &LeafStorage, row: &[ScalarValue], place: Option<&dyn Fn(u64, usize) -> error::Result<u64>>,
    ) -> Result<[u8; 8], Error> {
        self.insert_row(table, row, false, None, place, &[])
    }

    pub fn insert_with_arbiters(
        &self, table: &LeafStorage, row: &[ScalarValue], place: Option<&dyn Fn(u64, usize) -> error::Result<u64>>,
        arbiters: &[TabletId],
    ) -> Result<[u8; 8], Error> {
        self.insert_row(table, row, false, None, place, arbiters)
    }

    pub fn insert_rewritten(&self, table: &LeafStorage, row: &[ScalarValue]) -> Result<(), Error> {
        self.insert_rewritten_with_notice(table, row, None)
    }

    pub fn insert_rewritten_with_notice(
        &self, table: &LeafStorage, row: &[ScalarValue], notice: Option<&dyn Fn(String)>,
    ) -> Result<(), Error> {
        self.insert_row(table, row, true, notice, None, &[]).map(drop)
    }

    fn insert_row(
        &self, table: &LeafStorage, row: &[ScalarValue], rewrite: bool, notice: Option<&dyn Fn(String)>,
        place: Option<&dyn Fn(u64, usize) -> error::Result<u64>>,
        arbiters: &[TabletId],
    ) -> Result<[u8; 8], Error> {
        let input = row;
        let mut physical =
            if table.codec.columns().first().is_some_and(|c| {
                c.id == 1 && c.visibility == catalog_types::ColumnVisibility::Hidden
            }) {
                let id = self.writes.reserve_row_id(table.base.tablet).map_err(Error::Engine)?;
                let mut values = row.to_vec();
                *values.first_mut().ok_or(Error::InvalidRow)? =
                    ScalarValue::bigint(id.try_into().map_err(|_| Error::InvalidRow)?);
                Some((id, values))
            } else {
                None
            };
        let row = physical.as_ref().map_or(row, |(_, values)| values.as_slice());
        let writer = self.writes.writer_xid();
        let value = if rewrite {
            table.codec.encode_rewrite(row, writer)?
        } else {
            table.codec.encode(row, None, writer)?
        };
        // The primary key is separate from the encoded image. A page-aware
        // allocator can therefore use the final tuple size before indexing it.
        if let (Some((id, values)), Some(place)) = (&mut physical, place) {
            let id = place(*id, table.codec.heap_tuple_bytes(&value)?).map_err(Error::Engine)?;
            values[0] = ScalarValue::bigint(id.try_into().map_err(|_| Error::InvalidRow)?);
        }
        let row = physical.as_ref().map_or(input, |(_, values)| values.as_slice());
        let key = row_key(&table.codec, row)?;
        self.write_row(
            table.base,
            RowWrite::Insert {
                key: &key,
                value: &value,
            },
            index_keys(self.actor, table, &key, None, Some(row), notice, arbiters),
        )?;
        Ok(key)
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
            index_keys(self.actor, table, &key, Some(row), None, None, &[]),
        )
    }

    /// Return the physical key of the new version. In a heap even an
    /// in-place logical UPDATE retires the previous tuple's locator.
    pub fn update(
        &self,
        table: &LeafStorage,
        before: &[ScalarValue],
        after: &[ScalarValue],
        assigned: &[u64],
        place: Option<&dyn Fn(u64, usize) -> error::Result<u64>>,
    ) -> Result<[u8; 8], Error> {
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
        // A heap locator (ctid) addresses a tuple version. Retiring it also
        // removes every index posting that still points to the old version.
        if table.codec.columns()[table.codec.primary_slot()].visibility == catalog_types::ColumnVisibility::Hidden {
            self.delete(table, before)?;
            let next = self.insert_row(table, after, false, None, place, &[])?;
            // A bitmap scan can retain the original posting position when
            // all indexed attributes are unchanged. Treat expression and
            // partial indexes conservatively without re-evaluating them.
            let unchanged = |id| table.codec.columns().iter().position(|c| c.id == id)
                .is_some_and(|slot| before[slot] == after[slot]);
            let same_index_keys = !table.indexes.is_empty() && table.indexes.iter().all(|index| {
                index.predicate.is_none() && if index.parts.is_empty() {
                    unchanged(index.column)
                } else {
                    index.parts.iter().all(|part| match part {
                        crate::KeyPart::Column(slot, _, _) => before[*slot] == after[*slot],
                        crate::KeyPart::Included(id) => unchanged(*id),
                        _ => false,
                    })
                }
            });
            self.writes.record_heap_update(table.base.tablet, key, next, same_index_keys).map_err(Error::Engine)?;
            return Ok(next);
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
            index_keys(self.actor, table, &key, Some(before), Some(after), None, &[]),
        )?;
        Ok(key)
    }
}
