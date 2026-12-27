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
                    // A prior branch may already have installed triggers on
                    // the same leaf, notably for self-referential keys.
                    let snapshot = self.tx.view()?;
                    let current = CatalogEdit {
                        actor: self.actor, path: self.path, catalog: self.catalog,
                        tx: self.tx, snapshot: snapshot.as_ref(), reserved_constraints: Default::default(),
                    };
                    let read = current.writer().read;
                    // A check adopted earlier in this attach no longer owns
                    // an independent action branch on the referenced root.
                    if let Some(actual) = read.get::<Constraint>(key.oid)? {
                        if side.follows(read, &actual)? {
                            current.copy_foreign_branch(&actual, &leaf, side, &actual.conname)?;
                        }
                    }
                }
            }
        }
        Ok(())
    }

    pub(super) fn extend_foreign_key(&self, key: &Constraint, child: &Class, parent: &Class) -> Result<(), Error> {
        self.expand_foreign_side(key, child, Side::Check, &key.conname)?;
        // For self references both walks visit the same locked partitions.
        // The check triggers can already have changed pg_class.relhastriggers.
        if parent.oid == child.oid && parent.relkind == "p" {
            let snapshot = self.tx.view()?;
            let current = CatalogEdit {
                actor: self.actor, path: self.path, catalog: self.catalog,
                tx: self.tx, snapshot: snapshot.as_ref(), reserved_constraints: Default::default(),
            };
            current.expand_foreign_side(key, parent, Side::Action, &key.conname)
        } else {
            self.expand_foreign_side(key, parent, Side::Action, &key.conname)
        }
    }

    fn expand_foreign_side(&self, key: &Constraint, class: &Class, side: Side, base: &str) -> Result<(), Error> {
        if class.relkind == "p" {
            // A DETACH has already removed an edge in this transaction.
            let w = self.writer();
            let snapshot = w.tx.view()?;
            let read = Reader { snapshot: snapshot.as_ref(), ..w.read };
            let links = read.children_in_lock_order(class.oid)?;
            let default = read.require::<Partitioned>(class.oid)?.partdefid;
            // Keep sibling order and visit the default partition last.
            let ordinary = links.iter().filter(|link| link.inhrelid != default);
            let fallback = links.iter().filter(|link| link.inhrelid == default);
            for link in ordinary.chain(fallback) {
                let leaf = self.lock_child(link.inhrelid, ShareRowExclusive)?;
                self.copy_foreign_branch(key, &leaf, side, base)?;
            }
        }
        Ok(())
    }

    fn copy_foreign_branch(&self, key: &Constraint, leaf: &Class, side: Side, base: &str) -> Result<(), Error> {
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
        let constraints = read.constraints(child.oid)?;
        if matches!(side, Side::Check) {
            // Reuse an equivalent local check and its descendants. Its old
            // action triggers are now supplied by the partitioned parent.
            if let Some(existing) = constraints.iter().find(|c| {
                c.contype == "f" && c.conparentid == Oid::INVALID
                    && c.conkey == next.conkey && c.confrelid == next.confrelid
                    && c.conindid == next.conindid && c.confkey == next.confkey
                    && c.confupdtype == next.confupdtype && c.confdeltype == next.confdeltype
                    && c.confdelsetcols == next.confdelsetcols && c.confmatchtype == next.confmatchtype
                    && c.condeferrable == next.condeferrable && c.condeferred == next.condeferred
            }) {
                if existing.conenforced != next.conenforced {
                    return Err(Error::PartitionMembership(format!(
                        r#"constraint "{}" enforceability conflicts with constraint "{}" on relation "{}""#,
                        key.conname, existing.conname, leaf.relname,
                    )));
                }
                let mut attached = existing.clone();
                attached.conparentid = key.oid;
                attached.conislocal = 0;
                attached.coninhcount = 1;
                attached.convalidated |= key.convalidated;
                for action in read.children::<Constraint>(Oid(2665), existing.conrelid)? {
                    if action.conparentid == existing.oid {
                        w.remove_foreign_actions(&action)?;
                    }
                }
                for trigger in read.children::<Trigger>(Oid(2699), existing.oid)? {
                    if trigger.tgrelid == existing.confrelid && trigger.tgfoid != Oid(1644) && trigger.tgfoid != Oid(1645) {
                        w.remove_object(ObjectAddress::whole(Trigger::DEF.oid, trigger.oid))?;
                    } else {
                        let parent = read.foreign_trigger_parent(key.oid, trigger.tgfoid)?;
                        w.reparent_foreign_trigger(trigger, parent)?;
                    }
                }
                self.update_foreign_branch(existing, &attached, Some(key))?;
                let owner = ObjectAddress::constraint(existing.oid);
                w.record_dependency(owner, ObjectAddress::constraint(key.oid), DependencyKind::PartitionPrimary)?;
                w.record_dependency(owner, ObjectAddress::relation(leaf.oid), DependencyKind::PartitionSecondary)?;
                return Ok(());
            }
        }
        if constraints.iter().any(|c| c.conname == next.conname) {
            for suffix in 1u64.. {
                let candidate = format!("{base}_{suffix}");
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
        self.expand_foreign_side(&next, leaf, side, base)
    }

    pub(in crate::edit) fn detach_foreign_keys(&self, id: Oid) -> Result<(), Error> {
        let w = self.writer();
        let r = w.read;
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
                    w.reparent_foreign_trigger(trigger, Oid::INVALID)?;
                }
                // The check triggers keep their identity and firing modes.
                // Only the action side becomes independent again.
                for spec in local.foreign_triggers(None)?.filter(|spec| !spec.check) {
                    w.install_foreign_trigger(&local, spec, r)?;
                }
            }
            // Removing the edge can revise an ancestor's relhassubclass.
            // Lock against the new tree, while the former action names
            // are still reserved by the parent's constraints.
            let snapshot = self.tx.view()?;
            let current = CatalogEdit {
                actor: self.actor, path: self.path, catalog: self.catalog,
                tx: self.tx, snapshot: snapshot.as_ref(), reserved_constraints: Default::default(),
            };
            current.expand_foreign_side(&local, &parent, Side::Action, &local.conname)?;
        }
        for key in r.children::<Constraint>(Oid(5003), id)? {
            if key.conparentid != Oid::INVALID && Side::Action.follows(r, &key)? {
                w.remove_foreign_actions(&key)?;
            }
        }
        Ok(())
    }
}

impl Writer<'_> {
    /// Fresh RI triggers depend on their constraint alone. Adopting
    /// existing check triggers also creates the two partition dependencies.
    fn reparent_foreign_trigger(self, trigger: Trigger, parent: Oid) -> Result<(), Error> {
        let object = ObjectAddress::whole(Trigger::DEF.oid, trigger.oid);
        let mut next = trigger.clone();
        next.tgparentid = parent;
        self.change(Some(&trigger), Some(&next))?;
        if parent != Oid::INVALID {
            self.record_dependency(object, ObjectAddress::whole(Trigger::DEF.oid, parent),
                DependencyKind::PartitionPrimary)?;
            self.record_dependency(object, ObjectAddress::relation(trigger.tgrelid),
                DependencyKind::PartitionSecondary)?;
        } else {
            for edge in self.read.outgoing(object)? {
                if matches!(edge.deptype.as_str(), "P" | "S") { self.remove(&edge)?; }
            }
        }
        Ok(())
    }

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
