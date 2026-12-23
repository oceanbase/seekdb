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

use super::*;
use catalog_storage::ObjectLockMode::{self, AccessExclusive, ShareUpdateExclusive};

#[derive(Clone, Copy, Debug)]
pub enum ReplicaIdentity<'a> {
    Default,
    Full,
    Nothing,
    Index(&'a str),
}

impl CatalogEdit<'_> {
    fn table_index(
        &self,
        table: &Class,
        name: &str,
        mode: ObjectLockMode,
    ) -> Result<(Class, IndexEntry), Error> {
        let r = self.writer().read;
        let relation = r
            .class(name, table.relnamespace)?
            .ok_or_else(|| Error::MissingTableIndex(name.into(), table.relname.clone()))?;
        let entry = r
            .get::<IndexEntry>(relation.oid)?
            .filter(|e| e.indrelid == table.oid)
            .ok_or_else(|| Error::WrongTableIndex(name.into(), table.relname.clone()))?;
        let index = self.lock_resolved(relation, mode, None)?;
        Ok((index, entry))
    }

    fn select_index(
        &self,
        table: Oid,
        target: Option<Oid>,
        flag: fn(&mut IndexEntry) -> &mut i64,
    ) -> Result<(), Error> {
        let w = self.writer();
        for old in w.read.children::<IndexEntry>(Oid(2678), table)? {
            let mut next = old.clone();
            *flag(&mut next) = (Some(old.indexrelid) == target).into();
            if old != next {
                w.change(Some(&old), Some(&next))?;
            }
        }
        w.invalidate_relation(table)
    }

    fn cluster_index(&self, table: &Class, name: &str, mode: ObjectLockMode) -> Result<(Oid, bool), Error> {
        let (index, entry) = self.table_index(table, name, mode)?;
        if entry.indpred.is_some() {
            return Err(Error::PartialClusterIndex(name.into()));
        }
        if mode == AccessExclusive && index.relam != crate::IndexAccess::Btree.oid() {
            return Err(Error::UnsupportedConstraint);
        }
        Ok((entry.indexrelid, entry.is_clustered_key(&index)))
    }

    pub fn lock_cluster_table(
        &self,
        name: TableName<'_>,
        index: Option<&str>,
    ) -> Result<(TableEdit, Option<Oid>), Error> {
        let class = self.lock_maintained_table(name)?;
        let previous;
        let index = match index {
            Some(index) => index,
            None => {
                let read = self.writer().read;
                let entry = read
                    .children::<IndexEntry>(Oid(2678), class.oid)?
                    .into_iter()
                    .find(|e| e.indisclustered != 0)
                    .ok_or_else(|| Error::NoClusterIndex(class.relname.clone()))?;
                previous = read.require::<Class>(entry.indexrelid)?;
                &previous.relname
            }
        };
        let (target, clustered_key) = self.cluster_index(&class, index, AccessExclusive)?;
        let edit = self.open_locked(class, name.schema)?;
        let secondary = !clustered_key;
        // Only a heap can receive new row IDs in secondary-key order.
        if secondary && !edit.table().schema().columns.first().is_some_and(|c| !c.definition.visible) {
            return Err(Error::UnsupportedConstraint);
        }
        self.select_index(edit.table().oid, Some(target), |e| &mut e.indisclustered)?;
        Ok((edit, secondary.then_some(target)))
    }

    pub fn set_cluster_index(
        &self,
        name: TableName<'_>,
        expected: RelationVersion,
        index: Option<&str>,
    ) -> Result<(), Error> {
        let class =
            self.lock_expected_relation(name, expected, ShareUpdateExclusive, &["r", "p"])?;
        let target = index
            .map(|i| self.cluster_index(&class, i, ShareUpdateExclusive).map(|(oid, _)| oid))
            .transpose()?;
        self.select_index(class.oid, target, |e| &mut e.indisclustered)
    }

    pub fn set_replica_identity(
        &self,
        name: TableName<'_>,
        expected: RelationVersion,
        identity: ReplicaIdentity<'_>,
    ) -> Result<(), Error> {
        let class = self.lock_expected_relation(name, expected, AccessExclusive, &["r", "p"])?;
        let w = self.writer();
        let (kind, target) = match identity {
            ReplicaIdentity::Default => ("d", None),
            ReplicaIdentity::Full => ("f", None),
            ReplicaIdentity::Nothing => ("n", None),
            ReplicaIdentity::Index(name) => {
                let (_, entry) = self.table_index(&class, name, catalog_storage::ObjectLockMode::Share)?;
                if entry.indisunique == 0 {
                    return Err(Error::ReplicaNotUnique(name.into()));
                }
                for (invalid, reason) in [
                    (entry.indimmediate == 0, "non-immediate"),
                    (entry.indexprs.is_some(), "expression"),
                    (entry.indpred.is_some(), "partial"),
                    (entry.indisvalid == 0 && class.relkind != "p", "invalid"),
                ] {
                    if invalid {
                        return Err(Error::InvalidReplicaIndex(reason, name.into()));
                    }
                }
                for n in super::adopt_index::attributes(&entry)?
                    .into_iter()
                    .take(entry.indnkeyatts as usize)
                {
                    let key = (i64::from(class.oid) << 16) | i64::from(n);
                    let attr = w.read.require::<Attribute>(key)?;
                    if attr.attnotnull == 0 {
                        return Err(Error::ReplicaNullable(name.into(), attr.attname));
                    }
                }
                ("i", Some(entry.indexrelid))
            }
        };
        if class.relreplident != kind {
            let next = Class {
                relreplident: kind.into(),
                ..class.clone()
            };
            w.change(Some(&class), Some(&next))?;
        }
        self.select_index(class.oid, target, |e| &mut e.indisreplident)
    }
}
