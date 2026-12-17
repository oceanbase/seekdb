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

//! Manual attachment reuses an existing index and its storage. Membership
//! and any resulting changes in ancestor validity commit together.
use super::*;
use catalog_storage::ObjectLockMode::AccessExclusive;

impl CatalogEdit<'_> {
    pub fn attach_index(&self, parent: TableName<'_>, child: TableName<'_>) -> Result<(), Error> {
        let w = self.writer();
        let r = w.read;
        let resolve = |name, child| {
            let class = self.relation_target(r, name)?.ok_or(Error::TableNotFound)?;
            match class.relkind.as_str() {
                "I" => {}
                "i" if child => {}
                "i" => {
                    return Err(Error::UnsupportedAlter {
                        action: "ATTACH PARTITION",
                        relation: class.relname,
                        kind: "indexes",
                    })
                }
                _ => {
                    return Err(Error::NotAnIndex {
                        name: class.relname,
                        child,
                    })
                }
            }
            let index = r.require::<IndexEntry>(class.oid)?;
            let table = r.require::<Class>(index.indrelid)?;
            self.require_owner(&table)?;
            Ok((class, index, table))
        };
        let (parent, root, base) = resolve(parent, false)?;
        let (child, index, leaf) = resolve(child, true)?;
        // Serialize against table membership changes before locking indexes.
        let base = self.lock_relation_path(base, AccessExclusive)?;
        let leaf = self.lock_relation_path(leaf, AccessExclusive)?;
        let parent = self.lock_relation_path(parent, AccessExclusive)?;
        let child = self.lock_relation_path(child, AccessExclusive)?;
        let reject = |definition, detail| Error::IndexAttachment {
            parent: parent.relname.clone(),
            child: child.relname.clone(),
            definition,
            detail,
        };
        if child.relispartition != 0 {
            if r.partition_link(child.oid)?.inhparent == parent.oid {
                return w.refresh_index_ancestors(parent.oid);
            }
            return Err(reject(
                false,
                format!(
                    r#"Index "{}" is already attached to another index."#,
                    child.relname
                ),
            ));
        }
        if leaf.relispartition == 0 || r.partition_link(leaf.oid)?.inhparent != base.oid {
            return Err(reject(
                false,
                format!(
                    r#"Index "{}" is not an index on any partition of table "{}"."#,
                    child.relname, base.relname
                ),
            ));
        }
        for link in r.children::<Inheritance>(Oid(2187), parent.oid)? {
            if r.require::<IndexEntry>(link.inhrelid)?.indrelid == leaf.oid {
                let other = r.require::<Class>(link.inhrelid)?;
                return Err(reject(
                    false,
                    format!(
                        r#"Another index "{}" is already attached for partition "{}"."#,
                        other.relname, leaf.relname
                    ),
                ));
            }
        }
        let constraints = r.children::<Constraint>(Oid(2665), base.oid)?;
        let definition =
            Definition::stored(r, &root, &constraints)?.project(r, base.oid, leaf.oid)?;
        if parent.relam != child.relam
            || root.indclass != index.indclass
            || root.indcollation != index.indcollation
            || root.indisexclusion != index.indisexclusion
            || !definition.matches(r, &index, true)?
        {
            return Err(reject(true, "The index definitions do not match.".into()));
        }
        if let Some((_, owner)) = definition.constraint {
            let key = r.children::<Constraint>(Oid(2665), leaf.oid)?.into_iter()
                .find(|c| c.conindid == child.oid && matches!(c.contype.as_str(), "u" | "p" | "x"))
                .ok_or_else(|| reject(true, format!(
                    r#"The index "{}" belongs to a constraint in table "{}" but no constraint exists for index "{}"."#,
                    parent.relname, base.relname, child.relname
                )))?;
            w.attach_key(&key, owner)?;
        }
        let mut next = child.clone();
        w.link_index(&mut next, leaf.oid, parent.oid)?;
        w.change(Some(&child), Some(&next))?;
        w.refresh_index_ancestors(parent.oid)
    }
}

impl Writer<'_> {
    pub(super) fn attach_key(self, old: &Constraint, parent: Oid) -> Result<(), Error> {
        let mut next = old.clone();
        next.conparentid = parent;
        next.conislocal = 0;
        next.coninhcount = 1;
        self.change(Some(old), Some(&next))?;
        self.link_constraint(&next)
    }

    pub(super) fn refresh_index_ancestors(self, mut id: Oid) -> Result<(), Error> {
        // Read our own changes at each level, including the new link and
        // the validity bit we just set on the lower partitioned index.
        loop {
            let current = self.tx.view()?;
            let r = Reader {
                snapshot: current.as_ref(),
                ..self.read
            };
            let index = r.require::<IndexEntry>(id)?;
            let mut missing: BTreeSet<_> = r
                .children::<Inheritance>(Oid(2187), index.indrelid)?
                .into_iter()
                .map(|edge| edge.inhrelid)
                .collect();
            for link in r.children::<Inheritance>(Oid(2187), id)? {
                let child = r.require::<IndexEntry>(link.inhrelid)?;
                if child.indisvalid != 0 {
                    missing.remove(&child.indrelid);
                }
            }
            let valid = i64::from(missing.is_empty());
            if index.indisvalid == valid {
                break;
            }
            let mut next = index.clone();
            next.indisvalid = valid;
            self.change(Some(&index), Some(&next))?;
            self.invalidate_relation(index.indrelid)?;
            if r.require::<Class>(id)?.relispartition == 0 {
                break;
            }
            id = r.partition_link(id)?.inhparent;
        }
        Ok(())
    }
}
