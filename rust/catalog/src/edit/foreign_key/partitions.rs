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

//! The referencing side inherits checks, the referenced side inherits
//! actions. A self-reference therefore produces two distinct branches.
use super::*;

#[derive(Clone, Copy)]
enum Side { Check, Action }

impl Side {
    fn relation(self, key: &Constraint) -> Oid {
        match self { Self::Check => key.conrelid, Self::Action => key.confrelid }
    }

    fn follows(self, read: Reader<'_>, key: &Constraint) -> Result<bool, Error> {
        if key.conparentid == Oid::INVALID { return Ok(true); }
        let root = read.require::<Constraint>(key.conparentid)?;
        Ok(self.relation(key) != self.relation(&root))
    }
}

impl CatalogEdit<'_> {
    pub fn inherit_foreign_keys(&self, name: TableName<'_>) -> Result<(), Error> {
        let r = self.writer().read;
        let ns = r.namespace(name.schema)?.ok_or(Error::SchemaNotFound)?;
        let leaf = r.class(name.table, ns)?.ok_or(Error::TableNotFound)?;
        let parent = r.partition_link(leaf.oid)?.inhparent;
        for (side, index) in [(Side::Check, Oid(2665)), (Side::Action, Oid(5003))] {
            for key in r.children::<Constraint>(index, parent)? {
                if key.contype == "f" && side.follows(r, &key)? {
                    self.copy_foreign_branch(&key, &leaf, side)?;
                }
            }
        }
        Ok(())
    }

    pub(super) fn extend_foreign_key(&self, key: &Constraint, child: &Class, parent: &Class) -> Result<(), Error> {
        self.expand_foreign_side(key, child, Side::Check)?;
        // For self references both walks visit the same locked partitions.
        // The check triggers can already have changed pg_class.relhastriggers.
        if parent.oid == child.oid && parent.relkind == "p" {
            let snapshot = self.tx.view()?;
            let current = CatalogEdit {
                actor: self.actor, path: self.path, catalog: self.catalog,
                tx: self.tx, snapshot: snapshot.as_ref(), reserved_constraints: Default::default(),
            };
            current.expand_foreign_side(key, parent, Side::Action)
        } else {
            self.expand_foreign_side(key, parent, Side::Action)
        }
    }

    fn expand_foreign_side(&self, key: &Constraint, class: &Class, side: Side) -> Result<(), Error> {
        if class.relkind == "p" {
            // A DETACH has already removed an edge in this transaction.
            let w = self.writer();
            let snapshot = w.tx.view()?;
            let read = Reader { snapshot: snapshot.as_ref(), ..w.read };
            for link in read.children::<Inheritance>(Oid(2187), class.oid)? {
                let leaf = self.lock_child(link.inhrelid, ShareRowExclusive)?;
                self.copy_foreign_branch(key, &leaf, side)?;
            }
        }
        Ok(())
    }

    fn copy_foreign_branch(&self, key: &Constraint, leaf: &Class, side: Side) -> Result<(), Error> {
        let w = self.writer();
        let r = w.read;
        let translate = |encoded: &str| -> Result<String, Error> {
            let names = crate::foreign_key::numbers(encoded)?.into_iter().map(|n| {
                Ok(r.require::<Attribute>((i64::from(side.relation(key)) << 16) | n)?.attname)
            }).collect::<Result<Vec<_>, Error>>()?;
            Ok(array(&attributes(r, leaf.oid, &names)?))
        };
        let mut next = key.clone();
        next.oid = w.oid()?;
        next.conparentid = key.oid;
        next.conislocal = 0;
        next.coninhcount = 1;
        match side {
            Side::Check => {
                next.conrelid = leaf.oid;
                next.connamespace = leaf.relnamespace;
                next.conkey = translate(&key.conkey)?;
                next.confdelsetcols = key.confdelsetcols.as_deref().map(translate).transpose()?;
            }
            Side::Action => {
                next.confrelid = leaf.oid;
                next.confkey = Some(translate(key.confkey.as_deref().ok_or(Error::InvalidCatalog)?)?);
                next.conindid = r.children::<Inheritance>(Oid(2187), key.conindid)?.into_iter()
                    .map(|link| r.require::<IndexEntry>(link.inhrelid))
                    .collect::<Result<Vec<_>, _>>()?.into_iter()
                    .find(|entry| entry.indrelid == leaf.oid).ok_or(Error::InvalidCatalog)?.indexrelid;
            }
        }
        let child = r.require::<Class>(next.conrelid)?;
        let referenced = r.require::<Class>(next.confrelid)?;
        let snapshot = w.tx.view()?;
        let read = Reader { snapshot: snapshot.as_ref(), ..r };
        if read.constraints(child.oid)?.iter().any(|c| c.conname == next.conname) {
            for suffix in 1u64.. {
                let candidate = format!("{}_{suffix}", key.conname);
                if !read.named::<Constraint>(Oid(2664), &candidate)?.iter().any(|c| c.connamespace == child.relnamespace) {
                    next.conname = candidate;
                    break;
                }
            }
        }
        w.insert(&next)?;
        for edge in next.foreign_dependencies()? {
            w.record_dependency(edge.dependent, edge.referenced, edge.kind)?;
        }
        let owner = ObjectAddress::constraint(next.oid);
        w.record_dependency(owner, ObjectAddress::constraint(key.oid), DependencyKind::PartitionPrimary)?;
        w.record_dependency(owner, ObjectAddress::relation(leaf.oid), DependencyKind::PartitionSecondary)?;
        if next.conenforced != 0 {
            w.install_foreign_triggers(&next, &child, &referenced, Some(key))?;
        }
        self.expand_foreign_side(&next, leaf, side)
    }

    pub(in crate::edit) fn detach_foreign_keys(&self, id: Oid) -> Result<(), Error> {
        let w = self.writer();
        let r = w.read;
        for key in r.children::<Constraint>(Oid(5003), id)? {
            if key.conparentid != Oid::INVALID && Side::Action.follows(r, &key)? {
                w.remove_foreign_actions(&key)?;
            }
        }
        for key in r.children::<Constraint>(Oid(2665), id)? {
            if key.contype != "f" || key.conparentid == Oid::INVALID || !Side::Check.follows(r, &key)? {
                continue;
            }
            let mut local = key.clone();
            local.conparentid = Oid::INVALID;
            local.conislocal = 1;
            local.coninhcount = 0;
            for dep in r.outgoing(ObjectAddress::constraint(key.oid))? {
                if matches!(dep.deptype.as_str(), "P" | "S") { w.remove(&dep)?; }
            }
            w.change(Some(&key), Some(&local))?;
            let parent = r.require::<Class>(key.confrelid)?;
            if key.conenforced != 0 {
                for trigger in r.children::<Trigger>(Oid(2699), key.oid)? {
                    w.remove_object(ObjectAddress::whole(Trigger::DEF.oid, trigger.oid))?;
                }
                w.install_foreign_triggers(&local, &r.require::<Class>(id)?, &parent, None)?;
            }
            self.expand_foreign_side(&local, &parent, Side::Action)?;
        }
        Ok(())
    }
}

impl Writer<'_> {
    fn remove_foreign_actions(self, key: &Constraint) -> Result<(), Error> {
        for child in self.read.children::<Constraint>(Oid(2665), key.conrelid)? {
            if child.conparentid == key.oid { self.remove_foreign_actions(&child)?; }
        }
        for trigger in self.read.children::<Trigger>(Oid(2699), key.oid)? {
            self.remove_object(ObjectAddress::whole(Trigger::DEF.oid, trigger.oid))?;
        }
        self.remove_object(ObjectAddress::constraint(key.oid))
    }
}
