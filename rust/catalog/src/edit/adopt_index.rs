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

//! ADD CONSTRAINT USING INDEX reuses a validated unique index. The former
//! column dependencies move to the constraint, which owns the index.
use super::*;
use catalog_storage::ObjectLockMode;

pub(super) fn attributes(entry: &IndexEntry) -> Result<Vec<i16>, Error> {
    entry
        .indkey
        .split_ascii_whitespace()
        .map(|s| s.parse().map_err(|_| Error::InvalidCatalog))
        .collect()
}

impl CatalogEdit<'_> {
    pub fn lock_constraint_index(
        &self,
        table: ColumnTarget<'_>,
        index: &str,
        name: Option<&str>,
        primary: bool,
    ) -> Result<(Oid, InlineIndex), Error> {
        let r = self.writer().read;
        if table.class.relkind == "p" {
            return Err(Error::PartitionedIndexAdoption);
        }
        if table.class.relkind != "r" {
            return Err(Error::UnsupportedConstraint);
        }
        let idx = r
            .class(index, table.class.relnamespace)?
            .ok_or_else(|| Error::MissingTableIndex(index.into(), table.name().into()))?;
        let entry = r
            .get::<IndexEntry>(idx.oid)?
            .filter(|e| e.indrelid == table.oid())
            .ok_or_else(|| Error::WrongTableIndex(index.into(), table.name().into()))?;
        let idx = self.lock_resolved(idx, ObjectLockMode::AccessExclusive, None)?;
        if r.outgoing(ObjectAddress::relation(entry.indexrelid))?.iter().any(|dep| {
            dep.deptype == "i" && dep.refclassid == Constraint::DEF.oid
        }) {
            return Err(Error::IndexAlreadyOwned(index.into()));
        }
        if entry.indisunique == 0 {
            return Err(Error::IndexNotUnique(index.into()));
        }
        if primary && entry.indnullsnotdistinct != 0 {
            return Err(Error::PrimaryNullsNotDistinct);
        }
        if entry.indpred.is_some() || entry.indexprs.is_some() || entry.indisvalid == 0 {
            return Err(Error::UnsupportedConstraint);
        }
        let fields = attributes(&entry)?
            .into_iter()
            .map(|n| r.require::<Attribute>((i64::from(table.oid()) << 16) | i64::from(n)))
            .collect::<Result<Vec<_>, Error>>()?;
        let count = usize::try_from(entry.indnkeyatts)?;
        let keys = fields.get(..count).ok_or(Error::InvalidCatalog)?;
        // A constraint declares the columns' default B-tree ordering. In
        // particular, adopting a primary key will retire the old root and
        // encode the base tablet with those column semantics.
        let classes = r.index_classes(crate::opclass::BTREE, keys)?;
        let collations = IndexEntry::collations(keys);
        let mut stored_classes = entry.indclass.split_ascii_whitespace();
        let mut stored_collations = entry.indcollation.split_ascii_whitespace();
        for (i, ((order, class), collation)) in entry.key_orders()?.iter()
            .zip(classes.split_ascii_whitespace()).zip(collations.split_ascii_whitespace()).enumerate()
        {
            if idx.relam != crate::opclass::BTREE || order.descending || order.nulls_first
                || stored_classes.next() != Some(class) || stored_collations.next() != Some(collation)
            {
                return Err(Error::IndexNonDefaultOrder(index.into(), i + 1));
            }
        }
        if stored_classes.next().is_some() || stored_collations.next().is_some() {
            return Err(Error::InvalidCatalog);
        }
        let mut columns: Vec<_> = fields.into_iter().map(|a| a.attname.into_bytes()).collect();
        let include = columns.split_off(count);
        Ok((
            entry.indexrelid,
            InlineIndex {
                timing: Default::default(),
                include,
                only: false,
                columns,
                primary,
                unique: true,
                nulls_not_distinct: entry.indnullsnotdistinct != 0,
                generated: false,
                name: name.unwrap_or(index).as_bytes().to_vec(),
            },
        ))
    }

    /// Re-open after publishing any ALTER TYPE rewrite so a rename never
    /// overwrites the new index root with the pre-rewrite catalog image.
    pub fn adopt_constraint_index(
        &self,
        owner: Oid,
        oid: Oid,
        key: &InlineIndex,
    ) -> Result<(), Error> {
        let w = self.writer();
        let base = w.read.require::<Class>(owner)?;
        let mut class = w.read.require::<Class>(oid)?;
        let entry = w.read.require::<IndexEntry>(oid)?;
        if entry.indrelid != owner {
            return Err(Error::InvalidCatalog);
        }
        let address = ObjectAddress::relation(oid);
        for row in w.read.outgoing(address)? {
            let dep = row.edge()?;
            if dep.kind == DependencyKind::Internal {
                return Err(Error::IndexAlreadyOwned(class.relname));
            }
            if dep.kind == DependencyKind::Auto
                && dep.referenced.class_id == Class::DEF.oid
                && dep.referenced.object_id == owner
            {
                w.remove(&row)?;
            }
        }
        let name = std::str::from_utf8(&key.name).map_err(|_| Error::InvalidCatalog)?;
        let rename = name != class.relname;
        w.object_name(
            &base,
            name,
            false,
            if rename {
                NameScope::Both
            } else {
                NameScope::Constraint
            },
        )?;
        if rename || key.primary {
            let old = class.clone();
            class.relname = name.into();
            if key.primary {
                class.relfilenode = LocalTabletId(0);
            }
            w.change(Some(&old), Some(&class))?;
        }
        if key.primary {
            let next = IndexEntry {
                indisprimary: 1,
                ..entry.clone()
            };
            w.change(Some(&entry), Some(&next))?;
        }
        w.insert_key_constraint(
            &base,
            &class,
            &attributes(&entry)?,
            usize::try_from(entry.indnkeyatts)?,
            crate::index_keys::KeyConstraint {
                timing: Default::default(),
                oid: w.oid()?,
                primary: key.primary,
                inherited: false,
                parent: Oid::INVALID,
            },
        )?;
        w.invalidate_relation(owner)
    }
}
