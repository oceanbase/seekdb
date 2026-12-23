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

//! PostgreSQL describes out-of-line storage as a relation and a unique
//! index. SeekDB stores the values in the owner's Tablet. The auxiliary
//! catalog objects therefore own no independent filenodes or row types.

use super::*;

pub(crate) const NAMESPACE: Oid = Oid(99);

fn needs_toast(schema: &VersionedColumns) -> Result<bool, Error> {
    // PG's default 8 KiB heap page allows four tuples after page and item
    // headers. This estimate controls catalog visibility only.
    const THRESHOLD: usize = 2032;
    let mut bytes = 0usize;
    let mut attrs = 0usize;
    let mut eligible = false;
    let mut unbounded = false;
    for column in &schema.columns {
        let d = &column.definition;
        if !d.visible {
            continue;
        }
        attrs += 1;
        if !column.lifetime.contains(schema.generation) || d.storage.virtual_only {
            continue;
        }
        let ty = d.sql_type.clone().ok_or(Error::InvalidCatalog)?;
        let builtin = ty.builtin();
        let len = builtin.map_or(-1, Oid::len_bytes);
        bytes = bytes.next_multiple_of(match len {
            1 => 1,
            2 => 2,
            8 => 8,
            _ => 4,
        });
        if len > 0 {
            bytes += len as usize;
            continue;
        }
        let storage = d
            .storage_strategy
            .map_or_else(|| builtin.map_or("x", Oid::storage), |s| s.code());
        eligible |= storage != "p";
        match builtin {
            Some(Oid::BPCHAR | Oid::VARCHAR) if ty.typmod() >= 4 => {
                bytes += 4 + (ty.typmod() - 4) as usize * 4;
            }
            Some(Oid::NUMERIC) if ty.typmod() >= 4 => {
                let precision = (ty.typmod() - 4) as usize >> 16;
                bytes += 8 + 2 * (precision + 6) / 4;
            }
            _ => unbounded = true,
        }
    }
    Ok(eligible
        && (unbounded
            || (23 + attrs.div_ceil(8)).next_multiple_of(8) + bytes.next_multiple_of(8)
                > THRESHOLD))
}

pub(crate) struct Toast {
    pub table: Class,
    pub index: Class,
    pub entry: IndexEntry,
}

impl Toast {
    /// Fixed OIDs from PG19 DECLARE_TOAST_WITH_MACRO for shared catalogs
    /// present in this cluster. As for user tables, payload stays in the owner.
    pub(crate) fn shared_oids(owner: Oid) -> Option<(Oid, Oid)> {
        let (table, index) = match owner {
            oid if oid == SharedDescription::DEF.oid => (2846, 2847),
            oid if oid == DbRoleSetting::DEF.oid => (2966, 2967),
            oid if oid == Database::DEF.oid => (4177, 4178),
            oid if oid == Subscription::DEF.oid => (4183, 4184),
            oid if oid == Tablespace::DEF.oid => (4185, 4186),
            oid if oid == ParameterAcl::DEF.oid => (6244, 6245),
            _ => return None,
        };
        Some((Oid(table), Oid(index)))
    }

    pub(crate) fn shared(owner: &mut Class) -> Option<Self> {
        let (table, index) = Self::shared_oids(owner.oid)?;
        owner.reltoastrelid = table;
        let mut toast = Self::new(owner, index);
        toast.table.relisshared = 1;
        toast.index.relisshared = 1;
        toast.table.relreplident = "n".into();
        toast.entry.indisprimary = 1;
        Some(toast)
    }

    pub(crate) fn new(owner: &Class, index_id: Oid) -> Self {
        let oid = owner.reltoastrelid;
        let name = format!("pg_toast_{}", owner.oid);
        let mut table = Class::relation(
            oid,
            &name,
            NAMESPACE,
            LocalTabletId(0),
            "t",
            Oid::INVALID,
            3,
        );
        table.relam = Oid(2);
        table.relhasindex = 1;
        let mut index = Class::relation(
            index_id,
            &format!("{name}_index"),
            NAMESPACE,
            LocalTabletId(0),
            "i",
            Oid::INVALID,
            2,
        );
        for class in [&mut table, &mut index] {
            class.relowner = owner.relowner;
            class.relpersistence.clone_from(&owner.relpersistence);
        }
        let entry = IndexEntry {
            indexrelid: index_id,
            indrelid: oid,
            indisexclusion: 0, indisunique: 1,
            indisprimary: 0,
            indisvalid: 1,
            indisclustered: 0,
            indisreplident: 0,
            indisready: 1,
            indislive: 1,
            indnatts: 2,
            indnkeyatts: 2,
            indimmediate: 1,
            indnullsnotdistinct: 0,
            indpred: None,
            indcollation: "0 0".into(),
            indclass: IndexEntry::btree_classes([Oid::OID, Oid::INT4]),
            indoption: "0 0".into(),
            indkey: "1 2".into(),
            indexprs: None,
            _column: 0,
        };
        Self {
            table,
            index,
            entry,
        }
    }

    pub(crate) fn fields(class: &Class) -> Vec<Attribute> {
        [
            ("chunk_id", Oid::OID),
            ("chunk_seq", Oid::INT4),
            ("chunk_data", Oid::BYTEA),
        ]
        .into_iter()
        .take(class.relnatts as usize)
        .enumerate()
        .map(|(i, (name, ty))| {
            let mut attr = Attribute::catalog_column(class.oid, (i + 1) as i16, name, ty);
            attr.attstorage = "p".into();
            attr.attnotnull = 0;
            attr
        })
        .collect()
    }
}

impl Writer<'_> {
    fn toast_pair(self, oid: Oid) -> Result<[Class; 2], Error> {
        let entries = self.read.children::<IndexEntry>(Oid(2678), oid)?;
        let [entry] = entries.as_slice() else {
            return Err(Error::InvalidCatalog);
        };
        Ok([
            self.read.require(oid)?,
            self.read.require(entry.indexrelid)?,
        ])
    }

    pub(super) fn sync_toast_owner(self, owner: &Class) -> Result<(), Error> {
        if owner.reltoastrelid != Oid::INVALID {
            for old in self.toast_pair(owner.reltoastrelid)? {
                let mut next = old.clone();
                next.relowner = owner.relowner;
                next.relpersistence.clone_from(&owner.relpersistence);
                self.change(Some(&old), Some(&next))?;
            }
        }
        Ok(())
    }

    pub(super) fn reconcile_toast(
        self,
        owner: &mut Class,
        schema: &VersionedColumns,
        rewrite: bool,
    ) -> Result<(), Error> {
        let need = needs_toast(schema)?;
        if owner.reltoastrelid != Oid::INVALID {
            if rewrite && !need {
                let [table, index] = self.toast_pair(owner.reltoastrelid)?;
                self.remove_object(ObjectAddress::relation(index.oid))?;
                self.remove_object(ObjectAddress::relation(table.oid))?;
                owner.reltoastrelid = Oid::INVALID;
            }
            return Ok(());
        }
        if !need {
            return Ok(());
        }
        owner.reltoastrelid = self.oid()?;
        let toast = Toast::new(owner, self.oid()?);
        for class in [&toast.table, &toast.index] {
            self.insert(class)?;
            for attr in class.system_attributes().chain(Toast::fields(class)) {
                self.insert(&attr)?;
            }
        }
        self.insert(&toast.entry)?;
        self.record_dependency(
            ObjectAddress::relation(toast.table.oid),
            ObjectAddress::relation(owner.oid),
            DependencyKind::Internal,
        )?;
        for n in 1..=2 {
            self.record_dependency(
                ObjectAddress::relation(toast.index.oid),
                ObjectAddress::column(toast.table.oid, n)?,
                DependencyKind::Auto,
            )?;
        }
        Ok(())
    }
}
