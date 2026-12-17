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
use storage_row::TabletId;
use row_store::key;
use std::num::NonZeroU64;

mod records;
pub(crate) use records::Records;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct DatabaseId(pub u32);
pub(crate) const GLOBAL: DatabaseId = DatabaseId(0);
pub(crate) const FIRST: u32 = 16384;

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
        let index = self
            .indexes
            .iter()
            .find(|i| i.oid == oid && !i.primary)
            .ok_or(Error::InvalidCatalog)?;
        Ok(self.index_tablet(db, index))
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Reader<'a> {
    pub compiler: Option<crate::RowExpressionCompiler>,
    pub snapshot: &'a dyn View,
    pub db: DatabaseId,
    pub cache: Option<&'a crate::Cache>,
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
            // The class primary key is reserved for its executable descriptor.
            Some(cache) if T::DEF.oid != Class::DEF.oid => {
                cache.load(self.snapshot, T::DEF.tablet(self.db), &pk, read)
            }
            _ => read(),
        }
    }

    pub fn require<T: Record>(self, id: T::Key) -> Result<T> {
        self.get(id)?.ok_or(Error::InvalidCatalog)
    }

    pub fn lookup<T: Record>(self, index: Oid, search: &[u8]) -> Result<Option<T>> {
        let tablet = T::DEF.secondary(self.db, index)?;
        let read = || {
            self.records(tablet)
                .get(search)?
                .map(|k| self.require(primary(&k)?.try_into().map_err(|_| Error::InvalidCatalog)?))
                .transpose()
        };
        match self.cache {
            Some(cache) => cache.load(self.snapshot, tablet, search, read),
            None => read(),
        }
    }

    pub fn all<T: Record>(self) -> Result<Vec<T>> {
        self.records(T::DEF.tablet(self.db))
            .range(&[], None, |k, v| T::decode(primary(k)?, v))
    }

    /// A tuple descriptor uses positive attnums only, including dropped
    /// slots. The high bit of the packed int2 distinguishes system columns.
    pub(crate) fn inheritance_links(self, rel: Oid) -> Result<Vec<Inheritance>> {
        let base = Inheritance::key(rel, 0);
        self.records(Inheritance::DEF.tablet(self.db)).range(
            &key(base),
            Some(&key(base + (1 << 16))),
            |k,v| Inheritance::decode(primary(k)?,v),
        )
    }

    pub(crate) fn partition_link(self, rel: Oid) -> Result<Inheritance> {
        self.require::<Inheritance>(Inheritance::key(rel, 1))
    }

    pub fn attributes(self, rel: Oid) -> Result<Vec<Attribute>> {
        self.attribute_range(rel, 1 << 15)
    }

    pub fn all_attributes(self, rel: Oid) -> Result<Vec<Attribute>> {
        self.attribute_range(rel, 1 << 16)
    }

    fn attribute_range(self, rel: Oid, end: i64) -> Result<Vec<Attribute>> {
        let base = i64::from(rel) << 16;
        self.records(Attribute::DEF.tablet(self.db)).range(
            &key(base),
            Some(&key(base + end)),
            |k, v| Attribute::decode(primary(k)?, v),
        )
    }

    /// The first component of both signature indexes is NUL terminated.
    pub fn named<T: Record>(self, index: Oid, name: &str) -> Result<Vec<T>> {
        let mut lower = name.as_bytes().to_vec();
        lower.push(0);
        let mut upper = lower.clone();
        upper[name.len()] = 1;
        self.records(T::DEF.secondary(self.db, index)?)
            .range(&lower, Some(&upper), |_, v| {
                self.require(primary(v)?.try_into().map_err(|_| Error::InvalidCatalog)?)
            })
    }

    /// Fixed-width numeric prefixes use an exclusive successor boundary.
    pub(crate) fn dependency_rows(
        self,
        index: Oid,
        address: crate::ObjectAddress,
    ) -> Result<Vec<Dependency>> {
        let mut lower = pair(address.class_id, i64::from(address.object_id));
        let upper = if address.sub_id == 0 {
            pair(address.class_id, i64::from(address.object_id) + 1)
        } else {
            let mut end = lower.clone();
            lower.extend_from_slice(&i64::from(address.sub_id).to_be_bytes());
            end.extend_from_slice(&(i64::from(address.sub_id) + 1).to_be_bytes());
            end
        };
        self.records(Dependency::DEF.secondary(self.db, index)?)
            .range(&lower, Some(&upper), |_, v| self.require(primary(v)?))
    }

    pub fn children<T: Record>(self, index: Oid, rel: Oid) -> Result<Vec<T>> {
        let rel = i64::from(rel);
        self.records(T::DEF.secondary(self.db, index)?).range(
            &rel.to_be_bytes(),
            Some(&(rel + 1).to_be_bytes()),
            |_, v| self.require(primary(v)?.try_into().map_err(|_| Error::InvalidCatalog)?),
        )
    }

    pub(crate) fn filenode_relation(self, space: Oid, node: Oid) -> Result<Option<Oid>> {
        if node == Oid::INVALID {
            return Ok(None);
        }
        // The non-unique pg_class index has the relation OID as a suffix.
        let lower = pair(space, i64::from(node));
        let upper = pair(space, i64::from(node) + 1);
        let mut found = None;
        for class in self.records(Class::DEF.secondary(self.db, Oid(3455))?)
            .range(&lower, Some(&upper), |_, v| self.require::<Class>(primary(v)?.try_into().map_err(|_| Error::InvalidCatalog)?))? {
            if class.relpersistence != "t" && found.replace(class.oid).is_some() {
                return Err(Error::InvalidCatalog);
            }
        }
        Ok(found)
    }

    pub fn database(self, name: &str) -> Result<Reader<'a>> {
        let db = self
            .lookup::<Database>(Oid(2671), name.as_bytes())?
            .ok_or(Error::DatabaseNotFound)?;
        if db.oid == Oid::INVALID || db.datallowconn != 1 {
            return Err(Error::InvalidCatalog);
        }
        Ok(Reader {
            db: DatabaseId(db.oid.0),
            ..self
        })
    }

    pub fn namespace(self, name: &str) -> Result<Option<Oid>> {
        if name == "public" {
            return Ok(Some(Oid(2200)));
        }
        Ok(self
            .lookup::<Namespace>(Oid(2684), name.as_bytes())?
            .map(|n| n.oid))
    }
    pub fn class(self, name: &str, namespace: Oid) -> Result<Option<Class>> {
        self.lookup(Oid(2663), &qualified(name, namespace))
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Writer<'a> {
    pub read: Reader<'a>,
    pub tx: &'a dyn Edit,
}

impl Writer<'_> {
    /// A descriptor embeds index and constraint names even when its
    /// owning table layout and pg_class tuple are unchanged.
    pub fn invalidate_relation(self, id: Oid) -> Result<()> {
        let slot = crate::cache::slot(Class::DEF.tablet(self.read.db), &row_store::key(i64::from(id)));
        self.tx.invalidate(&[slot])?;
        Ok(())
    }


    pub fn ids(self, count: usize) -> Result<std::ops::Range<u64>> {
        let root = if self.read.db == GLOBAL {
            Database::DEF.oid
        } else {
            Class::DEF.oid
        };
        let count = NonZeroU64::new(count as u64).ok_or(Error::InvalidCatalog)?;
        let offset = u64::from(FIRST - 1);
        let range = self.tx.reserve(self.read.db.root(root), count, (1u64 << 32) - offset)?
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
        let pk = key(id);
        let old = before.map(T::indexes).unwrap_or_default();
        let new = after.map(T::indexes).unwrap_or_default();
        // Derive invalidations from the same keys as the index edits. Every
        // layout or index change also revises its owning pg_class record.
        let tablet = T::DEF.tablet(self.read.db);
        let mut slots = vec![crate::cache::slot(tablet, &pk)];
        for (index, k) in old.iter().chain(&new) {
            let secondary = T::DEF.secondary(self.read.db, *index)?;
            slots.push(crate::cache::slot(secondary, k));
            if *index == EnumMember::ORDER_INDEX {
                // The complete member table is cached by the enumtypid
                // prefix. A rename affects it even if the order key stays.
                let prefix = k.get(..size_of::<i64>()).ok_or(Error::InvalidCatalog)?;
                slots.push(crate::cache::slot(secondary, prefix));
            }
        }
        self.tx.invalidate(&slots)?;
        for (index, k) in old.iter().filter(|x| !new.contains(x)) {
            self.read
                .records(T::DEF.secondary(self.read.db, *index)?)
                .change(self.tx, k, Some(&pk), None)?;
        }
        for (index, k) in new.iter().filter(|x| !old.contains(x)) {
            self.read
                .records(T::DEF.secondary(self.read.db, *index)?)
                .change(self.tx, k, None, Some(&pk))?;
        }
        let old = before.map(T::encode).transpose()?;
        let new = after.map(T::encode).transpose()?;
        self.read
            .records(tablet)
            .change(self.tx, &pk, old.as_deref(), new.as_deref())?;
        Ok(())
    }
}

/// Reconstruct each secondary key from its owning tuple. Checking both keys
/// and cardinality also detects orphan entries left by incomplete changes.
pub(crate) fn validate_records<T: Record>(read: Reader<'_>) -> Result<()> {
    use std::collections::BTreeMap;
    let mut expected: BTreeMap<_, BTreeMap<_, _>> = T::DEF
        .indexes
        .iter()
        .filter(|idx| !idx.primary)
        .map(|idx| (idx.oid, BTreeMap::new()))
        .collect();
    for row in read.all::<T>()? {
        for (index, k) in row.indexes() {
            let keys = expected.get_mut(&index).ok_or(Error::InvalidCatalog)?;
            if keys.insert(k, key(row.key().into())).is_some() {
                return Err(Error::InvalidCatalog);
            }
        }
    }
    for (index, mut keys) in expected {
        read.records(T::DEF.secondary(read.db, index)?)
            .range(&[], None, |k, v| {
                if keys.remove(k).as_ref().map(|bytes| bytes.as_slice()) != Some(v) {
                    return Err(Error::InvalidCatalog);
                }
                Ok(())
            })?;
        if !keys.is_empty() {
            return Err(Error::InvalidCatalog);
        }
    }
    Ok(())
}
