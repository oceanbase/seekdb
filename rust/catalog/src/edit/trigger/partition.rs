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

//! Partitioned row triggers form a tree of catalog objects. Statement
//! triggers remain local to the relation named by the query.
use super::*;
use std::collections::BTreeMap;

impl CatalogEdit<'_> {
    /// Check the reverse DDL order too: a standalone table can already
    /// have row triggers that use a transition relation when attached.
    pub(in crate::edit) fn check_child_triggers(
        &self,
        child: &Class,
        partition: bool,
    ) -> Result<(), Error> {
        if child.relhastriggers == 0 {
            return Ok(());
        }
        for trigger in self
            .writer()
            .read
            .children::<Trigger>(Oid(2701), child.oid)?
        {
            if trigger.tgtype & 1 != 0
                && (trigger.tgoldtable.is_some() || trigger.tgnewtable.is_some())
            {
                return Err(Error::TransitionTriggerOnChild {
                    trigger: trigger.tgname,
                    table: child.relname.clone(),
                    partition,
                });
            }
        }
        Ok(())
    }

    /// The original row is already visible in this catalog snapshot.
    pub fn propagate_trigger(&self, oid: Oid, replace: bool) -> Result<(), Error> {
        let read = self.writer().read;
        let trigger = read.require::<Trigger>(oid)?;
        let root = read.require::<Class>(trigger.tgrelid)?;
        let tree = self.lock_hierarchy_with(root, ObjectLockMode::ShareRowExclusive, |_| Ok(()))?;
        for child in &tree[1..] {
            read.require_privileges(child, self.actor, Privileges::TRIGGER)?;
        }
        self.copy_trigger(&trigger, &tree[1..], replace)
    }

    /// CREATE PARTITION and ATTACH both enter here after the new
    /// inheritance edge and column numbers have been published locally.
    pub fn inherit_triggers(&self, parent: Oid, child: TableName<'_>) -> Result<(), Error> {
        let read = self.writer().read;
        if read.require::<Class>(parent)?.relhastriggers == 0 {
            return Ok(());
        }
        let triggers = read.children::<Trigger>(Oid(2701), parent)?;
        let mut rows = triggers
            .iter()
            .filter(|t| t.tgisinternal == 0 && t.tgtype & 1 != 0)
            .peekable();
        if rows.peek().is_none() {
            return Ok(());
        }
        let mode = ObjectLockMode::ShareRowExclusive;
        let root = self.lock_definition(child, &["r", "p"], mode)?;
        let tree = self.lock_hierarchy_with(root, mode, |_| Ok(()))?;
        for trigger in rows {
            self.copy_trigger(trigger, &tree, false)?;
        }
        Ok(())
    }

    fn copy_trigger(&self, source: &Trigger, tree: &[Class], replace: bool) -> Result<(), Error> {
        let w = self.writer();
        let columns = source.update_attributes(w.read)?;
        let mut owners = BTreeMap::from([(source.tgrelid, source.oid)]);
        // lock_hierarchy visits a partition only after its immediate parent.
        for child in tree {
            let parent = w.read.partition_link(child.oid)?.inhparent;
            let owner = *owners.get(&parent).ok_or(Error::InvalidCatalog)?;
            let existing = self.find_trigger(child, &source.tgname)?;
            if let Some(old) = &existing {
                old.check_replacement(child, replace, owner)?;
            }
            let mut trigger = source.clone();
            trigger.oid = match &existing {
                Some(old) => old.oid,
                None => w.oid()?,
            };
            trigger.tgrelid = child.oid;
            trigger.tgqual = self.inherited_condition(source, child.oid)?;
            trigger.tgparentid = owner;
            let mut attributes = Vec::with_capacity(columns.len());
            for column in &columns {
                let key = relation_name_key(child.oid, &column.attname);
                let attribute = w
                    .read
                    .lookup::<Attribute>(Oid(2658), &key)?
                    .filter(|a| a.attnum > 0 && a.attisdropped == 0)
                    .ok_or(Error::InvalidCatalog)?;
                attributes.push(attribute.attnum);
            }
            trigger.tgattr = attributes
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(" ");
            if source.tgconstraint != Oid::INVALID {
                let mut constraint = w.read.require::<Constraint>(source.tgconstraint)?;
                constraint.oid = w.oid()?;
                constraint.conrelid = child.oid;
                constraint.connamespace = child.relnamespace;
                w.insert(&constraint)?;
                w.record_dependency(
                    ObjectAddress::constraint(constraint.oid),
                    ObjectAddress::relation(child.oid),
                    DependencyKind::Auto,
                )?;
                trigger.tgconstraint = constraint.oid;
            }
            self.store_trigger(child, &trigger, existing.as_ref())?;
            owners.insert(child.oid, trigger.oid);
        }
        Ok(())
    }

    pub(super) fn visit_trigger_tree(
        &self,
        class: &Class,
        root: &Trigger,
        mode: ObjectLockMode,
        mut visit: impl FnMut(&Class, &Trigger) -> Result<(), Error>,
    ) -> Result<(), Error> {
        visit(class, root)?;
        if class.relkind != "p" || root.tgfoid == Trigger::UNIQUE_RECHECK {
            return Ok(());
        }
        let read = self.writer().read;
        let mut owners = BTreeMap::from([(class.oid, root.oid)]);
        for child in self
            .lock_hierarchy_with(class.clone(), mode, |_| Ok(()))?
            .into_iter()
            .skip(1)
        {
            let parent = read.partition_link(child.oid)?.inhparent;
            let Some(&owner) = owners.get(&parent) else {
                continue;
            };
            // Internal triggers have generated names distinct from their
            // parent's. The link, not the name, identifies each clone.
            let Some(inherited) = read
                .children::<Trigger>(Oid(2701), child.oid)?
                .into_iter()
                .find(|t| t.tgparentid == owner)
            else {
                // A partition added after a row-to-statement replacement
                // has no clone. Older partitions still follow the parent.
                if root.tgtype & 1 != 0 {
                    return Err(Error::InvalidCatalog);
                }
                continue;
            };
            visit(&child, &inherited)?;
            owners.insert(child.oid, inherited.oid);
        }
        Ok(())
    }

    /// Preserve independent definitions on the detached subtree, including
    /// their own descendants. Follow only the incoming partition edges.
    pub(in crate::edit) fn detach_triggers(&self, child: &Class) -> Result<(), Error> {
        if child.relhastriggers == 0 {
            return Ok(());
        }
        for trigger in self
            .writer()
            .read
            .children::<Trigger>(Oid(2701), child.oid)?
        {
            if trigger.tgisinternal == 0 && trigger.tgparentid != Oid::INVALID {
                self.visit_trigger_tree(
                    child,
                    &trigger,
                    ObjectLockMode::AccessExclusive,
                    |_, inherited| self.remove_clone(inherited),
                )?;
            }
        }
        Ok(())
    }

    fn remove_clone(&self, trigger: &Trigger) -> Result<(), Error> {
        let w = self.writer();
        w.remove_object(ObjectAddress::whole(Trigger::DEF.oid, trigger.oid))?;
        if trigger.tgconstraint != Oid::INVALID {
            w.remove_object(ObjectAddress::constraint(trigger.tgconstraint))?;
        }
        Ok(())
    }
}
