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

//! Statement triggers depend automatically on the table and normally on
//! their function. Replacing the function preserves its identity.
mod condition;
mod partition;
use super::*;
use sql_types::postgres::acl::Privileges;
use catalog_storage::ObjectLockMode;

impl Trigger {
    /// A recursive replacement can take over a local trigger while
    /// preserving its OID. An inherited one belongs to its parent only.
    fn check_replacement(&self, class: &Class, replace: bool, parent: Oid) -> Result<(), Error> {
        let names = || (self.tgname.clone(), class.relname.clone());
        if !replace {
            let (name, table) = names();
            return Err(Error::TriggerExists(name, table));
        }
        if self.tgisinternal != 0 || (self.tgparentid != Oid::INVALID && self.tgparentid != parent) {
            let (name, table) = names();
            return Err(Error::InheritedTrigger(name, table));
        }
        if self.tgconstraint != Oid::INVALID {
            let (name, table) = names();
            return Err(Error::ReplaceConstraintTrigger(name, table));
        }
        Ok(())
    }

    pub(crate) fn update_attributes(&self, read: Reader<'_>) -> Result<Vec<Attribute>, Error> {
        self.tgattr.split_ascii_whitespace().map(|field| {
            let number: i16 = field.parse().map_err(|_| Error::InvalidCatalog)?;
            if number <= 0 || self.tgtype & 16 == 0 { return Err(Error::InvalidCatalog); }
            let attribute = read.require::<Attribute>((i64::from(self.tgrelid) << 16) | i64::from(number))?;
            if attribute.attisdropped != 0 { return Err(Error::InvalidCatalog); }
            Ok(attribute)
        }).collect()
    }
}

impl CatalogEdit<'_> {
    pub fn stage_trigger_function(
        &self,
        name: TableName<'_>,
        program: crate::TriggerProgram,
        replace: bool,
        definer: bool,
    ) -> Result<(), Error> {
        check_name(name.table)?;
        let (prolang, prosrc, probin) = match program {
            crate::TriggerProgram::Block(oid, source) => (oid, source, None),
            crate::TriggerProgram::Native { library, symbol } => {
                if !self.superuser()? {
                    return Err(Error::PermissionDenied("language c"));
                }
                (Proc::C, symbol, Some(library))
            }
            crate::TriggerProgram::SuppressRedundantUpdates => return Err(Error::WrongObjectType),
        };
        let w = self.writer();
        let ns = self.creation_namespace(w.read, name.schema)?;
        self.require_language(prolang)?;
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
            proowner: self.actor, prosupport: Oid::INVALID, proparallel: "u".into(), prosecdef: definer.into(), proleakproof: 0, proacl: None,
            prolang, prosrc, probin,
            prorettype: Oid::TRIGGER,
            pronargs: 0,
            provariadic: Oid::INVALID,
            proargtypes: String::new(),
            proallargtypes: None, proargmodes: None, proargnames: None, pronargdefaults: 0, proargdefaults: None, prosqlbody: None, proconfig: None,
            proisstrict: 0,
            proretset: 0,
            provolatile: sql_types::postgres::routines::Volatility::Volatile,
            prokind: sql_types::postgres::routines::ProcedureKind::Function,
            _body: Vec::new(),
        };
        row.trigger_program()?;
        if let Some(old) = previous {
            if !w.read.role_privilege(self.actor, old.proowner, "USAGE")? {
                return Err(Error::NotOwner("function", old.proname));
            }
            row.proowner = old.proowner;
            row.proacl = old.proacl.clone();
            if old.prolang != prolang { return Err(Error::UnsupportedConstraint); }
            return w.change(Some(&old), Some(&row));
        }
        w.insert_with_defaults(&row, ns.oid)?;
        if row.procedural() {
            w.record_dependency(ObjectAddress::procedure(oid), ObjectAddress::whole(Language::DEF.oid, prolang), DependencyKind::Normal)?;
        }
        w.record_dependency(
            ObjectAddress::procedure(oid),
            ObjectAddress::namespace(ns.oid),
            DependencyKind::Normal,
        )
    }

    pub(super) fn find_trigger(&self, class: &Class, name: &str) -> Result<Option<Trigger>, Error> {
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
        name: &str,
        definition: &crate::TriggerDefinition<'_>,
    ) -> Result<Option<Oid>, Error> {
        let crate::TriggerDefinition {
            function, linked, event, arguments, old_table, new_table, columns, condition, replace, timing,
        } = *definition;
        check_name(name)?;
        let instead = event & 64 != 0;
        if !(4..=63).contains(&(event & !64)) || event & 33 == 33
            || (instead && (event & 3 != 1 || timing.is_some() || !columns.is_empty() || condition.is_some())) || arguments.len() > i16::MAX as usize {
            return Err(Error::UnsupportedConstraint);
        }
        let class = self.lock_with_privilege(
            table, if instead { &["v"] } else if event & 33 == 0 { &["r", "p", "v"] } else { &["r", "p"] }, ObjectLockMode::ShareRowExclusive, Privileges::TRIGGER,
        )?;
        let tgconstrrelid = if let Some(name) = linked {
            if timing.is_none() { return Err(Error::UnsupportedConstraint); }
            self.lock_with_privilege(name, &["r", "p", "v", "f"], ObjectLockMode::AccessShare, Privileges::TRIGGER)?.oid
        } else { Oid::INVALID };
        let existing = self.find_trigger(&class, name)?;
        if let Some(old) = &existing {
            old.check_replacement(&class, replace, Oid::INVALID)?;
        }
        let w = self.writer();
        if function >= Oid(crate::FIRST) {
            self.lock_procedure(function, ObjectLockMode::AccessShare)?;
        }
        let proc = w.read.require::<Proc>(function)?;
        if proc.prorettype != Oid::TRIGGER {
            return Err(Error::InvalidTriggerFunction(proc.proname));
        }
        if (old_table.is_some() || new_table.is_some())
            && (class.relkind == "v" || timing.is_some() || !columns.is_empty()
                || !matches!(event & !1, 4 | 8 | 16)
                || (old_table.is_some() && event & 4 != 0)
                || (new_table.is_some() && event & 8 != 0)
                || old_table == new_table)
        {
            return Err(Error::UnsupportedConstraint);
        }
        let program = proc.trigger_program()?;
        if matches!(program, crate::TriggerProgram::Native { .. }) && (old_table.is_some() || new_table.is_some()) {
            return Err(Error::UnsupportedConstraint);
        }
        if matches!(program, crate::TriggerProgram::SuppressRedundantUpdates) && event != (16 | 2 | 1) {
            return Err(Error::UnsupportedConstraint);
        }
        if !columns.is_empty() && event & 16 == 0 {
            return Err(Error::UnsupportedConstraint);
        }
        let mut attributes = Vec::new();
        for &name in columns {
            let attr = w.read.lookup::<Attribute>(Oid(2658), &relation_name_key(class.oid, name))?
                .filter(|a| a.attnum > 0 && a.attisdropped == 0)
                .ok_or_else(|| Error::UndefinedColumn(name.to_owned()))?;
            if attributes.contains(&attr.attnum) { return Err(Error::DuplicateColumn); }
            attributes.push(attr.attnum);
        }
        let mut args = Vec::new();
        for argument in arguments {
            if argument.contains('\0') { return Err(Error::UnsupportedConstraint); }
            args.extend_from_slice(argument.as_bytes());
            args.push(0);
        }
        let oid = match &existing {
            Some(old) => old.oid,
            None => w.oid()?,
        };
        let (tgdeferrable, tginitdeferred) = timing.unwrap_or_default().flags();
        let tgconstraint = if timing.is_some() {
            let constraint = Constraint {
                oid: w.oid()?, conname: name.into(), connamespace: class.relnamespace,
                contype: "t".into(), conrelid: class.oid, conindid: Oid::INVALID,
                condeferrable: tgdeferrable, condeferred: tginitdeferred,
                conperiod: 0, conenforced: 1, convalidated: 1,
                conparentid: Oid::INVALID, confrelid: Oid::INVALID,
                confkey: None, confupdtype: " ".into(), confdeltype: " ".into(),
                confdelsetcols: None, confmatchtype: " ".into(),
                contypid: Oid::INVALID, conexclop: None, conkey: "{}".into(),
                connoinherit: 1, conislocal: 1, coninhcount: 0, conbin: None,
            };
            w.insert(&constraint)?;
            w.record_dependency(ObjectAddress::constraint(constraint.oid),
                ObjectAddress::relation(class.oid), DependencyKind::Auto)?;
            constraint.oid
        } else { Oid::INVALID };
        let trigger = Trigger {
            oid,
            tgrelid: class.oid,
            tgparentid: Oid::INVALID,
            tgname: name.into(),
            tgfoid: function,
            tgtype: event,
            tgenabled: "O".into(),
            tgisinternal: 0,
            tgconstrrelid,
            tgconstrindid: Oid::INVALID,
            tgconstraint, tgdeferrable, tginitdeferred,
            tgnargs: arguments.len() as i64,
            tgattr: attributes.iter().map(ToString::to_string).collect::<Vec<_>>().join(" "),
            tgargs: args,
            tgqual: condition.map(|expr| self.store_condition(class.oid, expr.clone())).transpose()?,
            tgoldtable: old_table.map(str::to_owned),
            tgnewtable: new_table.map(str::to_owned),
        };
        self.store_trigger(&class, &trigger, existing.as_ref())?;
        // Only a new row definition propagates. Replacing the parent
        // with a statement trigger leaves prior row clones attached.
        Ok((class.relkind == "p" && event & 1 != 0).then_some(oid))
    }

    fn store_trigger(
        &self, class: &Class, trigger: &Trigger, existing: Option<&Trigger>,
    ) -> Result<(), Error> {
        let w = self.writer();
        let object = ObjectAddress::whole(Trigger::DEF.oid, trigger.oid);
        if let Some(old) = existing {
            w.change(Some(old), Some(trigger))?;
            for dependency in w.read.outgoing(object)? {
                w.remove(&dependency)?;
            }
        } else {
            w.insert(trigger)?;
        }
        if trigger.tgconstraint != Oid::INVALID {
            w.record_dependency(object, ObjectAddress::constraint(trigger.tgconstraint), DependencyKind::Internal)?;
        }
        if trigger.tgparentid != Oid::INVALID {
            w.record_dependency(object, ObjectAddress::whole(Trigger::DEF.oid, trigger.tgparentid),
                DependencyKind::PartitionPrimary)?;
            w.record_dependency(object, ObjectAddress::relation(class.oid), DependencyKind::PartitionSecondary)?;
        }
        w.record_dependency(object, ObjectAddress::relation(class.oid), DependencyKind::Auto)?;
        // A user constraint trigger has its own FROM link. It is not a
        // foreign key and leaves pg_constraint.confrelid unset.
        if trigger.tgconstrrelid != Oid::INVALID {
            w.record_dependency(object, ObjectAddress::relation(trigger.tgconstrrelid), DependencyKind::Auto)?;
        }
        for target in trigger.normal_dependencies(w.read)? {
            w.record_dependency(object, target, DependencyKind::Normal)?;
        }
        // PostgreSQL keeps this hint set after DROP until catalog maintenance.
        if class.relhastriggers == 0 {
            let mut next = class.clone();
            next.relhastriggers = 1;
            w.change(Some(class), Some(&next))?;
        }
        Ok(())
    }

    pub fn rename_trigger(
        &self, table: TableName<'_>, name: &str, dest: &str,
    ) -> Result<(), Error> {
        check_name(dest)?;
        let class = self.lock_definition(table, &["r", "p", "v"], ObjectLockMode::AccessExclusive)?;
        let current = self.find_trigger(&class, name)?
            .ok_or_else(|| Error::MissingTrigger(name.into(), class.relname.clone()))?;
        if current.tgparentid != Oid::INVALID {
            let read = self.writer().read;
            let parent = read.require::<Trigger>(current.tgparentid)?;
            let rel = read.require::<Class>(parent.tgrelid)?;
            return Err(Error::RenameChildTrigger(name.into(), class.relname, rel.relname));
        }
        self.visit_trigger_tree(&class, &current, ObjectLockMode::AccessExclusive, &|owner, old| {
            if self.find_trigger(owner, dest)?.is_some() {
                return Err(Error::TriggerExists(dest.into(), owner.relname.clone()));
            }
            let mut renamed = old.clone();
            renamed.tgname = dest.into();
            self.writer().change(Some(old), Some(&renamed))?;
            Ok(())
        })?;
        Ok(())
    }

    pub fn alter_trigger_mode(
        &self, table: TableName<'_>, change: crate::TriggerChange<'_>,
    ) -> Result<(), Error> {
        let class = self.lock_definition(table, &["r", "p"], ObjectLockMode::ShareRowExclusive)?;
        let w = self.writer();
        let mut found = false;
        for current in w.read.children::<Trigger>(Oid(2701), class.oid)? {
            if change.name.is_some_and(|name| name != current.tgname)
                || (change.user_only && current.tgisinternal != 0) {
                continue;
            }
            if current.tgisinternal != 0 && !self.superuser()? {
                return Err(Error::SystemTrigger(current.tgname));
            }
            found = true;
            let apply = |_: &Class, old: &Trigger| -> Result<(), Error> {
                if old.tgenabled != change.mode.code() {
                    let mut next = old.clone();
                    next.tgenabled = change.mode.code().into();
                    w.change(Some(old), Some(&next))?;
                }
                Ok(())
            };
            if change.only || current.tgtype & 1 == 0 {
                apply(&class, &current)?;
            } else {
                self.visit_trigger_tree(&class, &current, ObjectLockMode::ShareRowExclusive, &apply)?;
            }
        }
        if let Some(name) = change.name.filter(|_| !found) {
            return Err(Error::MissingTrigger(name.into(), class.relname));
        }
        Ok(())
    }

    pub fn trigger_for_drop(
        &self,
        table: TableName<'_>,
        name: &str,
    ) -> Result<Option<ObjectAddress>, Error> {
        let class = self.lock_definition(table, &["r", "p", "v"], ObjectLockMode::AccessExclusive)?;
        let existing = self.find_trigger(&class, name)?;
        if let Some(child) = existing.as_ref().filter(|t| t.tgparentid != Oid::INVALID) {
            let read = self.writer().read;
            let parent = read.require::<Trigger>(child.tgparentid)?;
            let rel = read.require::<Class>(parent.tgrelid)?;
            return Err(Error::DropChildTrigger(name.into(), class.relname, rel.relname));
        }
        Ok(existing.map(|t| if t.tgconstraint == Oid::INVALID || t.tgisinternal != 0 {
            ObjectAddress::whole(Trigger::DEF.oid, t.oid)
        } else { ObjectAddress::constraint(t.tgconstraint) }))
    }
}
