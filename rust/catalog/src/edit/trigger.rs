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
use super::*;
use sql_types::postgres::acl::Privileges;
use catalog_storage::ObjectLockMode;

pub struct TriggerDefinition<'a> {
    pub name: &'a str,
    pub function: Oid,
    pub event: i64,
    pub deferred: bool,
    pub arguments: &'a [&'a str],
    pub old_table: Option<&'a str>,
}

impl CatalogEdit<'_> {
    pub fn stage_trigger_function(
        &self,
        name: TableName<'_>,
        source: String,
        commands: &crate::TriggerProgram,
        replace: bool,
    ) -> Result<(), Error> {
        check_name(name.table)?;
        let w = self.writer();
        let ns = self.creation_namespace(w.read, name.schema)?;
        self.require_language(Proc::PLPGSQL)?;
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
            prolang: Proc::PLPGSQL,
            prorettype: Oid::TRIGGER,
            pronargs: 0,
            provariadic: Oid::INVALID,
            proargtypes: String::new(),
            proargnames: None, pronargdefaults: 0, proargdefaults: None, prosqlbody: None, proconfig: None,
            proisstrict: 0,
            proretset: 0,
            provolatile: sql_types::postgres::routines::Volatility::Volatile,
            prokind: sql_types::postgres::routines::ProcedureKind::Function,
            prosrc: source,
            _body: serde_json::to_vec(commands).map_err(|_| Error::InvalidCatalog)?,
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
        let TriggerDefinition { name, function, event, deferred, arguments, old_table } = definition;
        check_name(name)?;
        if !(4..=63).contains(&event) || event & 33 == 33 || arguments.len() > i16::MAX as usize {
            return Err(Error::UnsupportedConstraint);
        }
        let class = self.lock_with_privilege(
            table, &["r", "p"], ObjectLockMode::ShareRowExclusive, Privileges::TRIGGER,
        )?;
        if self.find_trigger(&class, name)?.is_some() {
            return Err(Error::TriggerExists(name.into(), class.relname));
        }
        let w = self.writer();
        self.lock_procedure(function, ObjectLockMode::AccessShare)?;
        let proc = w.read.require::<Proc>(function)?;
        if proc.prorettype != Oid::TRIGGER {
            return Err(Error::InvalidTriggerFunction(proc.proname));
        }
        if old_table.is_some() && !matches!(event, 8 | 16) {
            return Err(Error::UnsupportedConstraint);
        }
        match proc.trigger_program()? {
            crate::TriggerProgram::Perform { .. } if deferred && event == 5 => {}
            _ if deferred => return Err(Error::UnsupportedConstraint),
            crate::TriggerProgram::TransitionLoop { table, .. } if old_table == Some(&table) => {}
            crate::TriggerProgram::Block(_) if event & !2 == 32 => {}
            crate::TriggerProgram::Statement(_) if event & 1 == 0 => {}
            crate::TriggerProgram::UpdateRow(inserts)
                if event & 1 != 0 && (inserts.is_empty() || event & !3 == 16) => {}
            _ => return Err(Error::UnsupportedConstraint),
        }
        let mut args = Vec::new();
        for argument in arguments {
            if argument.contains('\0') { return Err(Error::UnsupportedConstraint); }
            args.extend_from_slice(argument.as_bytes());
            args.push(0);
        }
        let oid = w.oid()?;
        w.insert(&Trigger {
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
            tgoldtable: old_table.map(str::to_owned),
            tgnewtable: None,
        })?;
        let object = ObjectAddress::whole(Trigger::DEF.oid, oid);
        w.record_dependency(
            object,
            ObjectAddress::relation(class.oid),
            DependencyKind::Auto,
        )?;
        w.record_dependency(
            object,
            ObjectAddress::procedure(function),
            DependencyKind::Normal,
        )?;
        // PostgreSQL keeps this hint set after DROP until catalog maintenance.
        if class.relhastriggers == 0 {
            let mut next = class.clone();
            next.relhastriggers = 1;
            w.change(Some(&class), Some(&next))?;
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
        Ok(existing.map(|t| ObjectAddress::whole(Trigger::DEF.oid, t.oid)))
    }
}
