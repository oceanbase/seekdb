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

use crate::{records::*, Error, Oid, Result};
use catalog_storage::{Edit, View};
use storage_row::{Mutation, TabletId};
use row_store::key;
use std::num::NonZeroU64;

mod locks;
pub(crate) use locks::{lock_or_retry, with_lock_retry};
mod lookup;
mod records;
pub(crate) use records::Records;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct DatabaseId(pub u32);
pub(crate) const GLOBAL: DatabaseId = DatabaseId(0);
pub(crate) const FIRST: u32 = Oid::FIRST_USER.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct LocalTabletId(pub u32);

impl DatabaseId {
    pub fn tablet(self, local: LocalTabletId) -> TabletId {
        TabletId((u64::from(self.0) << 32) | u64::from(local.0))
    }
    pub fn local_tablet(self, tablet: TabletId) -> Result<LocalTabletId> {
        if Self::of(tablet) != self {
            return Err(Error::InvalidCatalog);
        }
        Ok(LocalTabletId(tablet.0 as u32))
    }
    pub fn lock_key(self, oid: Oid) -> Result<NonZeroU64> {
        if oid == Oid::INVALID {
            return Err(Error::InvalidCatalog);
        }
        NonZeroU64::new((u64::from(self.0) << 32) | u64::from(oid.0)).ok_or(Error::InvalidCatalog)
    }
    pub(crate) fn decode_relation_lock(key: NonZeroU64) -> (Self, Oid) {
        (Self((key.get() >> 32) as u32), Oid(key.get() as u32))
    }
    pub fn relation_lock(self, oid: Oid) -> Result<NonZeroU64> {
        let shared = oid.0 < FIRST && TABLES.iter().any(|d| d.shared && d.includes(oid));
        (if shared { GLOBAL } else { self }).lock_key(oid)
    }
    pub fn root(self, oid: Oid) -> TabletId {
        self.tablet(LocalTabletId(oid.0))
    }
    fn of(tablet: TabletId) -> Self {
        Self((tablet.0 >> 32) as u32)
    }
}

// Native catalogs are non-partitioned. Bootstrap and internal reads must be
// able to locate each tablet before pg_class itself can be read.
impl Definition {
    pub fn scope(&self, db: DatabaseId) -> DatabaseId {
        if self.shared {
            GLOBAL
        } else {
            db
        }
    }

    pub fn tablet(&self, db: DatabaseId) -> TabletId {
        self.scope(db).root(self.oid)
    }

    pub fn index_tablet(&self, db: DatabaseId, index: &IndexDefinition) -> TabletId {
        if index.primary {
            self.tablet(db)
        } else {
            self.scope(db).root(index.oid)
        }
    }

    pub(crate) fn secondary(&self, db: DatabaseId, oid: Oid) -> Result<TabletId> {
        let index = self.secondary_index(oid).ok_or(Error::InvalidCatalog)?;
        Ok(self.index_tablet(db, index))
    }

    fn secondary_index(&self, oid: Oid) -> Option<&IndexDefinition> {
        self.indexes.iter().find(|i| i.oid == oid && !i.primary)
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Reader<'a> {
    pub compiler: Option<crate::RowExpressionCompiler>,
    pub snapshot: &'a dyn View,
    pub db: DatabaseId,
    pub cache: Option<&'a crate::Cache>,
}

/// Look up a record in the primary-key order returned by Reader::all.
pub(crate) fn find_by_oid<T: Record<Key = Oid>>(rows: &[T], oid: Oid) -> Option<&T> {
    let index = rows.binary_search_by_key(&oid, T::key).ok()?;
    Some(&rows[index])
}

// Only cache name scans whose prefixes are also invalidated by the writer.
// Constraint name lookups use the same encoding on a different index.
fn caches_overloads(index: Oid) -> bool {
    matches!(index, Proc::SIGNATURE_INDEX | Operator::SIGNATURE_INDEX)
}

fn primary(bytes: &[u8]) -> Result<i64> {
    Ok(
        (u64::from_be_bytes(bytes.try_into().map_err(|_| Error::InvalidCatalog)?) ^ (1 << 63))
            as i64,
    )
}

impl<'a> Reader<'a> {
    fn records(self, tablet: TabletId) -> Records<'a> {
        Records {
            tablet,
            snapshot: self.snapshot,
        }
    }

    pub fn get<T: Record>(self, id: T::Key) -> Result<Option<T>> {
        let id: i64 = id.into();
        let pk = key(id);
        let read = || {
            self.records(T::DEF.tablet(self.db))
                .get(&pk)?
                .map(|b| T::decode(id, &b))
                .transpose()
        };
        match self.cache {
            Some(cache) => {
                cache.load(self.snapshot, T::DEF.tablet(self.db), &pk, read)
            }
            _ => read(),
        }
    }

    pub fn require<T: Record>(self, id: T::Key) -> Result<T> {
        self.get(id)?.ok_or(Error::InvalidCatalog)
    }

    // A secondary index stores an encoded primary key, never a copy of the row.
    fn indexed_row<T: Record>(self, locator: &[u8]) -> Result<T> {
        let id = primary(locator)?.try_into().map_err(|_| Error::InvalidCatalog)?;
        self.require(id)
    }

    pub fn lookup<T: Record>(self, index: Oid, search: &[u8]) -> Result<Option<T>> {
        let tablet = T::DEF.secondary(self.db, index)?;
        let read = || {
            self.records(tablet)
                .get(search)?
                .map(|k| self.indexed_row::<T>(&k))
                .transpose()
        };
        match self.cache {
            Some(cache) => cache.load(self.snapshot, tablet, search, read),
            None => read(),
        }
    }

    fn primary_range<T: Record>(self, lower: &[u8], upper: Option<&[u8]>) -> Result<Vec<T>> {
        let mut rows = Vec::new();
        self.records(T::DEF.tablet(self.db)).scan(lower, upper, &mut |key, value| {
            rows.push(T::decode(primary(key)?, value)?);
            Ok(())
        })?;
        Ok(rows)
    }

    fn index_range<T: Record>(self, index: Oid, lower: &[u8], upper: &[u8]) -> Result<Vec<T>> {
        let mut rows = Vec::new();
        self.records(T::DEF.secondary(self.db, index)?).scan(lower, Some(upper), &mut |_, locator| {
            rows.push(self.indexed_row::<T>(locator)?);
            Ok(())
        })?;
        Ok(rows)
    }

    /// A forward scan yields one visible row per key. The signed integer
    /// key encoding preserves numeric order, including for OID keys.
    pub fn all<T: Record>(self) -> Result<Vec<T>> {
        self.primary_range(&[], None)
    }

    pub(crate) fn large_object_pages(self, oid: Oid) -> Result<Vec<LargeObject>> {
        let base = i64::from(oid) << 32;
        self.primary_range(&key(base), Some(&key(base + (1_i64 << 31))))
    }

    pub(crate) fn inheritance_links(self, rel: Oid) -> Result<Vec<Inheritance>> {
        let base = Inheritance::key(rel, 0);
        self.primary_range(&key(base), Some(&key(base + (1 << 16))))
    }

    pub(crate) fn partition_link(self, rel: Oid) -> Result<Inheritance> {
        self.require::<Inheritance>(Inheritance::key(rel, 1))
    }

    /// The first component is NUL terminated. Share all candidates across
    /// schemas and leave visibility and overload resolution to the caller.
    pub fn named<T: Record>(self, index: Oid, name: &str) -> Result<Vec<T>> {
        let mut lower = name.as_bytes().to_vec();
        lower.push(0);
        let read = || {
            let mut upper = lower.clone();
            upper[name.len()] = 1;
            self.index_range(index, &lower, &upper)
        };
        match self.cache {
            Some(cache) if caches_overloads(index) && !name.as_bytes().contains(&0) => {
                cache.load(self.snapshot, T::DEF.secondary(self.db, index)?, &lower, read)
            }
            _ => read(),
        }
    }

    /// Fixed-width numeric prefixes use an exclusive successor boundary.
    fn dependency_rows(
        self,
        index: Oid,
        address: crate::ObjectAddress,
    ) -> Result<Vec<Dependency>> {
        let mut lower = pair(address.class_id, i64::from(address.object_id));
        let upper = if address.sub_id == 0 {
            pair(address.class_id, i64::from(address.object_id) + 1)
        } else {
            // -1 is the final unsigned byte prefix. Its successor is the
            // next object, since adding one to the signed value wraps to 0.
            lower.extend_from_slice(&i64::from(address.sub_id).to_be_bytes());
            row_store::prefix_end(lower.clone()).ok_or(Error::InvalidCatalog)?
        };
        self.index_range(index, &lower, &upper)
    }

    pub fn children<T: Record>(self, index: Oid, rel: Oid) -> Result<Vec<T>> {
        let rel = i64::from(rel);
        self.index_range(index, &rel.to_be_bytes(), &(rel + 1).to_be_bytes())
    }

    pub(crate) fn filenode_relation(self, space: Oid, node: Oid) -> Result<Option<Oid>> {
        if node == Oid::INVALID {
            return Ok(None);
        }
        // The non-unique pg_class index has the relation OID as a suffix.
        let lower = pair(space, i64::from(node));
        let upper = pair(space, i64::from(node) + 1);
        let mut found = None;
        for class in self.index_range::<Class>(Oid(3455), &lower, &upper)? {
            if class.relpersistence != "t" && found.replace(class.oid).is_some() {
                return Err(Error::InvalidCatalog);
            }
        }
        Ok(found)
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Writer<'a> {
    pub read: Reader<'a>,
    pub tx: &'a dyn Edit,
}

impl Writer<'_> {
    pub(crate) fn lock_catalog_row(self, tablet: TabletId, oid: Oid) -> Result<()> {
        use catalog_storage::RowLockResult;
        let key = row_store::key(i64::from(oid));
        match self.tx.lock_row(tablet, &key, self.read.snapshot.version())? {
            RowLockResult::Locked => Ok(()),
            RowLockResult::Updated => Err(Error::TupleUpdated),
            RowLockResult::Deleted => Err(Error::TupleDeleted),
        }
    }

    /// A descriptor embeds index and constraint names even when its
    /// owning table layout and pg_class tuple are unchanged.
    pub fn invalidate_relation(self, id: Oid) -> Result<()> {
        let slot = crate::cache::slot(Class::DEF.tablet(self.read.db), &row_store::key(i64::from(id)));
        self.tx.invalidate(&[slot])?;
        Ok(())
    }

    pub fn ids(self, count: usize) -> Result<std::ops::Range<u64>> {
        let count = NonZeroU64::new(count as u64).ok_or(Error::InvalidCatalog)?;
        let offset = u64::from(FIRST - 1);
        let range = self.tx.reserve_oids(self.read.db.0, count, (1u64 << 32) - offset)?
            .ok_or(Error::IdExhausted)?;
        Ok((range.start + offset)..(range.end + offset))
    }
    pub fn oid(self) -> Result<Oid> {
        Ok(Oid(self.ids(1)?.start.try_into()?))
    }

    pub fn insert<T: Record>(self, row: &T) -> Result<()> {
        self.change(None, Some(row))
    }
    pub fn remove<T: Record>(self, row: &T) -> Result<()> {
        self.change(Some(row), None)
    }

    pub fn change<T: Record>(self, before: Option<&T>, after: Option<&T>) -> Result<()> {
        if before.zip(after).is_some_and(|(a, b)| a.key() != b.key()) {
            return Err(Error::InvalidCatalog);
        }
        let id = before.or(after).ok_or(Error::InvalidCatalog)?.key().into();
        self.change_row(
            &T::DEF,
            id,
            before.map(|row| row as &dyn RowImage),
            after.map(|row| row as &dyn RowImage),
            before == after,
        )
    }

    fn change_row(
        self,
        definition: &Definition,
        id: i64,
        before: Option<&dyn RowImage>,
        after: Option<&dyn RowImage>,
        unchanged: bool,
    ) -> Result<()> {
        let pk = key(id);
        let old = before.map(RowImage::indexes).unwrap_or_default();
        let new = after.map(RowImage::indexes).unwrap_or_default();
        let tablet = self.update_indexes(definition, &pk, &old, &new)?;
        // Even an unchanged row invalidates catalog cache slots, but writer
        // metadata alone must never install a new row version.
        if unchanged {
            return Ok(());
        }
        let old = before.map(|row| row.encode(None)).transpose()?;
        let new = after.map(|row| row.encode(Some(self.tx.writer_xid()))).transpose()?;
        self.read
            .records(tablet)
            .change(self.tx, &pk, old.as_deref(), new.as_deref())?;
        Ok(())
    }

    fn update_indexes(
        self,
        definition: &Definition,
        pk: &[u8],
        old: &[(Oid, Vec<u8>)],
        new: &[(Oid, Vec<u8>)],
    ) -> Result<TabletId> {
        // Derive invalidations from the same keys as the index edits. Every
        // layout or index change also revises its owning pg_class record.
        let tablet = definition.tablet(self.read.db);
        let mut slots = vec![crate::cache::slot(tablet, pk)];
        for (index, k) in old.iter().chain(new) {
            let secondary = definition.secondary(self.read.db, *index)?;
            slots.push(crate::cache::slot(secondary, k));
            if *index == EnumMember::ORDER_INDEX {
                // The complete member table is cached by the enumtypid
                // prefix. A rename affects it even if the order key stays.
                let prefix = k.get(..size_of::<i64>()).ok_or(Error::InvalidCatalog)?;
                slots.push(crate::cache::slot(secondary, prefix));
            } else if caches_overloads(*index) {
                // Invalidate old and new overload lists, including catalog
                // changes that preserve the complete signature.
                let end = k.iter().position(|&b| b == 0).ok_or(Error::InvalidCatalog)?;
                slots.push(crate::cache::slot(secondary, &k[..=end]));
            }
        }
        self.tx.invalidate(&slots)?;
        for (index, k) in old.iter().filter(|x| !new.contains(x)) {
            self.read
                .records(definition.secondary(self.read.db, *index)?)
                .change(self.tx, k, Some(pk), None)?;
        }
        for (oid, key) in new.iter().filter(|x| !old.contains(x)) {
            let index = definition.secondary_index(*oid).ok_or(Error::InvalidCatalog)?;
            let entry = if index.unique {
                Mutation::insert(key, pk)
            } else {
                // The encoded key already includes the primary key of this row.
                Mutation::put(key, pk)
            };
            self.tx.change(definition.index_tablet(self.read.db, index), entry)?;
        }
        Ok(tablet)
    }
}
