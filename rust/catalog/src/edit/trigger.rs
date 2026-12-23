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

//! Triggers depend automatically on the table and normally on
//! their function. Replacing the function preserves its identity.
use super::*;
use sql_types::postgres::acl::Privileges;
use catalog_storage::ObjectLockMode;

pub struct TriggerDefinition<'a> {
    pub name: &'a str,
    pub function: Oid,
    pub event: i64,
    pub deferred: bool,
    pub arguments: &'a [&'a str],
    pub transitions: crate::TransitionNames,
}

impl CatalogEdit<'_> {
    pub fn stage_trigger_function(
        &self,
        name: TableName<'_>,
        source: String,
        replace: bool,
    ) -> Result<(), Error> {
        check_name(name.table)?;
        let w = self.writer();
        let ns = self.creation_namespace(w.read, name.schema)?;
        self.require_language(PLPGSQL_LANGUAGE)?;
        let key = procedure_key(name.table, "", ns.oid);
        let previous = w.read.lookup::<Proc>(Oid(2691), &key)?;
        let oid = if let Some(old) = &previous {
            if !replace {
                return Err(Error::FunctionExists(name.table.into()));
            }
            self.lock_procedure(old.oid, ObjectLockMode::AccessExclusive)?;
            if old.prorettype != Oid::TRIGGER {
                return Err(Error::WrongObjectType);
            }
            old.oid
        } else {
            w.oid()?
        };
        let mut row = Proc {
            oid,
            proname: name.table.into(),
            pronamespace: ns.oid,
            proowner: self.actor, proparallel: "u".into(), prosecdef: 0, proleakproof: 0, proacl: None,
            prolang: PLPGSQL_LANGUAGE,
            prorettype: Oid::TRIGGER,
            pronargs: 0,
            provariadic: Oid::INVALID,
            proargtypes: String::new(),
            proargnames: None, pronargdefaults: 0, proargdefaults: None, prosqlbody: None, proconfig: None,
            proisstrict: 0,
            proretset: 0,
            provolatile: sql_types::postgres::routines::Volatility::Volatile,
            prokind: sql_types::postgres::routines::ProcedureKind::Function,
            prosrc: source.clone(), probin: None,
            _body: serde_json::to_vec(&crate::relation::TriggerProgram::Block(source))
                .map_err(|_| Error::InvalidCatalog)?,
        };
        if let Some(old) = previous {
            if !w.read.role_privilege(self.actor, old.proowner, "USAGE")? {
                return Err(Error::NotOwner("function", old.proname));
            }
            row.proowner = old.proowner;
            row.proacl = old.proacl.clone();
            return w.change(Some(&old), Some(&row));
        }
        w.insert_with_defaults(&row, ns.oid)?;
        w.record_dependency(
            ObjectAddress::procedure(oid),
            ObjectAddress::namespace(ns.oid),
            DependencyKind::Normal,
        )
    }

    fn find_trigger(&self, class: &Class, name: &str) -> Result<Option<Trigger>, Error> {
        let trigger = self
            .writer()
            .read
            .children::<Trigger>(Oid(2701), class.oid)?
            .into_iter()
            .find(|t| t.tgname == name);
        Ok(trigger)
    }

    pub fn stage_trigger(
        &self,
        table: TableName<'_>,
        definition: TriggerDefinition<'_>,
    ) -> Result<(), Error> {
        let TriggerDefinition { name, function, event, deferred, arguments, transitions } = definition;
        check_name(name)?;
        if !(4..=63).contains(&event) || event & 33 == 33 || arguments.len() > i16::MAX as usize {
            return Err(Error::UnsupportedConstraint);
        }
        let class = self.lock_with_privilege(
            table,
            &["r", "p"],
            ObjectLockMode::ShareRowExclusive,
            Privileges::TRIGGER,
        )?;
        if self.find_trigger(&class, name)?.is_some() {
            return Err(Error::TriggerExists(name.into(), class.relname));
        }
        if event & 1 != 0 && (transitions.old.is_some() || transitions.new.is_some()) {
            if class.relkind == "p" {
                return Err(Error::PartitionedRowTransition(class.relname));
            }
            if class.relispartition != 0 {
                return Err(Error::PartitionRowTransition);
            }
        }
        let w = self.writer();
        self.lock_procedure(function, ObjectLockMode::AccessShare)?;
        let proc = w.read.require::<Proc>(function)?;
        if proc.prorettype != Oid::TRIGGER {
            return Err(Error::InvalidTriggerFunction(proc.proname));
        }
        proc.trigger_source()?;
        let mut args = Vec::new();
        for argument in arguments {
            if argument.contains('\0') {
                return Err(Error::UnsupportedConstraint);
            }
            args.extend_from_slice(argument.as_bytes());
            args.push(0);
        }
        let oid = w.oid()?;
        let trigger = Trigger {
            oid,
            tgrelid: class.oid,
            tgparentid: Oid::INVALID,
            tgname: name.into(),
            tgfoid: function,
            tgtype: event,
            tgenabled: "O".into(),
            tgisinternal: 0,
            tgconstrrelid: Oid::INVALID,
            tgconstrindid: Oid::INVALID,
            tgconstraint: Oid::INVALID,
            tgdeferrable: deferred.into(),
            tginitdeferred: deferred.into(),
            tgnargs: arguments.len() as i64,
            tgattr: String::new(),
            tgargs: args,
            tgqual: None,
            tgoldtable: transitions.old,
            tgnewtable: transitions.new,
        };
        w.insert_trigger(&trigger)?;
        w.mark_triggers(&class)?;
        if event & 1 != 0 && class.relkind == "p" {
            let tree = self.lock_hierarchy(class, ObjectLockMode::ShareRowExclusive)?;
            w.clone_descendants(&trigger, tree.iter().skip(1))?;
            for child in tree.iter().skip(1) {
                w.mark_triggers(child)?;
            }
        }
        Ok(())
    }

    pub fn trigger_for_drop(
        &self,
        table: TableName<'_>,
        name: &str,
    ) -> Result<Option<ObjectAddress>, Error> {
        let class = self.lock_definition(table, &["r", "p"], ObjectLockMode::AccessExclusive)?;
        let existing = self.find_trigger(&class, name)?;
        if let Some(t) = existing.as_ref().filter(|t| t.tgparentid != Oid::INVALID) {
            let parent = self.writer().read.require::<Trigger>(t.tgparentid)?;
            let owner = self.writer().read.require::<Class>(parent.tgrelid)?;
            return Err(Error::InheritedTrigger(
                name.into(),
                class.relname,
                owner.relname,
            ));
        }
        Ok(existing.map(|t| ObjectAddress::whole(Trigger::DEF.oid, t.oid)))
    }
}

impl Writer<'_> {
    fn insert_trigger(self, trigger: &Trigger) -> Result<(), Error> {
        self.insert(trigger)?;
        let object = ObjectAddress::whole(Trigger::DEF.oid, trigger.oid);
        let kind = if trigger.tgparentid == Oid::INVALID {
            DependencyKind::Auto
        } else {
            self.record_dependency(
                object,
                ObjectAddress::whole(Trigger::DEF.oid, trigger.tgparentid),
                DependencyKind::PartitionPrimary,
            )?;
            DependencyKind::PartitionSecondary
        };
        self.record_dependency(object, ObjectAddress::relation(trigger.tgrelid), kind)?;
        self.record_dependency(
            object,
            ObjectAddress::procedure(trigger.tgfoid),
            DependencyKind::Normal,
        )
    }

    pub(super) fn mark_triggers(self, class: &Class) -> Result<(), Error> {
        if class.relhastriggers == 0 {
            let mut next = class.clone();
            next.relhastriggers = 1;
            self.change(Some(class), Some(&next))?;
        }
        Ok(())
    }

    fn clone_trigger(
        self,
        trigger: &Trigger,
        parent: Oid,
        child: &Class,
    ) -> Result<Trigger, Error> {
        if child.relhastriggers != 0
            && self
                .read
                .children::<Trigger>(Oid(2701), child.oid)?
                .iter()
                .any(|t| t.tgname == trigger.tgname)
        {
            return Err(Error::TriggerExists(
                trigger.tgname.clone(),
                child.relname.clone(),
            ));
        }
        let cloned = Trigger {
            oid: self.oid()?,
            tgrelid: child.oid,
            tgparentid: parent,
            ..trigger.clone()
        };
        self.insert_trigger(&cloned)?;
        Ok(cloned)
    }

    fn clone_descendants<'a>(
        self,
        root: &Trigger,
        children: impl Iterator<Item = &'a Class>,
    ) -> Result<(), Error> {
        let mut parents = std::collections::BTreeMap::from([(root.tgrelid, root.oid)]);
        for child in children {
            let owner = self.read.partition_link(child.oid)?.inhparent;
            let parent = *parents.get(&owner).ok_or(Error::InvalidCatalog)?;
            let trigger = self.clone_trigger(root, parent, child)?;

            if child.relkind == "p" {
                parents.insert(child.oid, trigger.oid);
            }
        }
        Ok(())
    }

    pub(super) fn inherit_triggers(
        self,
        parent: &Class,
        child: &mut Class,
        tree: Option<&LockedTree>,
    ) -> Result<bool, Error> {
        if child.relhastriggers != 0 {
            let triggers = self.read.children::<Trigger>(Oid(2701), child.oid)?;
            if let Some(t) = triggers.iter().find(|t| {
                t.tgtype & 1 != 0 && (t.tgoldtable.is_some() || t.tgnewtable.is_some())
            }) {
                return Err(Error::AttachRowTransition(t.tgname.clone(), child.relname.clone()));
            }
        }
        if parent.relhastriggers == 0 {
            return Ok(false);
        }
        let mut inherited = false;
        for trigger in self.read.children::<Trigger>(Oid(2701), parent.oid)? {
            if trigger.tgisinternal != 0 || trigger.tgtype & 1 == 0 {
                continue;
            }
            let cloned = self.clone_trigger(&trigger, trigger.oid, child)?;
            inherited = true;
            child.relhastriggers = 1;
            if let Some(tree) = tree {
                self.clone_descendants(
                    &cloned,
                    tree.parents
                        .iter()
                        .map(|p| &p.parent)
                        .chain(tree.tables.iter().map(|t| &t.before))
                        .filter(|c| c.oid != child.oid),
                )?;
            }
        }
        Ok(inherited)
    }

    pub(super) fn detach_triggers(self, table: Oid) -> Result<(), Error> {
        let mut pending: Vec<_> = self
            .read
            .children::<Trigger>(Oid(2701), table)?
            .into_iter()
            .filter(|t| t.tgparentid != Oid::INVALID)
            .collect();
        while let Some(trigger) = pending.pop() {
            let object = ObjectAddress::whole(Trigger::DEF.oid, trigger.oid);
            for dep in self.read.incoming(object)? {
                if dep.classid != Trigger::DEF.oid || dep.deptype != "P" {
                    return Err(Error::InvalidCatalog);
                }
                pending.push(self.read.require::<Trigger>(dep.objid)?);
            }
            for dep in self.read.outgoing(object)? {
                self.remove(&dep)?;
            }
            self.remove(&trigger)?;
        }
        Ok(())
    }
}
