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
use sql_spi::{Bind, Parameters};
use sql_types::query::NameConflict;

#[derive(PartialEq)]
enum Member {
    Field(usize),
    TableOid,
    Missing(String),
}

type SlotRef = (usize, Option<Member>);

pub(crate) enum Bindings<'a, 'p> {
    Locals(&'a Frame<'p>, Scope),
    Using(Vec<(SqlType, ScalarValue)>),
}

struct Locals<'a, 'p> {
    host: &'a dyn Host,
    frame: &'a Frame<'p>,
    scope: Scope,
    members: Vec<(usize, Member)>,
}

impl Bindings<'_, '_> {
    pub fn bind<T>(&self, host: &dyn Host, f: impl FnOnce(Bind<'_>) -> T) -> T {
        match self {
            Self::Using(values) => f(Bind::Positional(values)),
            Self::Locals(frame, scope) => f(Bind::Named(&mut Locals {
                host,
                frame,
                scope: *scope,
                members: Vec::new(),
            })),
        }
    }
}

impl Parameters for Locals<'_, '_> {
    fn scalar(&self, id: usize) -> Option<&ScalarValue> {
        // Member IDs are local to this binding. A NULL composite can also
        // look like an ordinary NULL until its fields have been populated.
        let ns = &self.frame.program.namespace;
        if ns.layouts.contains_key(ns.types.get(id)?) {
            return None;
        }
        self.frame.scalar_at(id)
    }

    fn projects_arguments(&self) -> bool {
        self.frame.program.projects_arguments()
    }

    fn conflict(&self) -> NameConflict<'_> {
        let frame = self.frame;
        let mode = frame.program.variable_conflict.unwrap_or_else(|| {
            use crate::syntax::VariableConflict;
            match self.host.setting("plpgsql.variable_conflict") {
                Some(sql_spi::Setting::Text(s)) if s == "use_variable" => {
                    VariableConflict::UseVariable
                }
                Some(sql_spi::Setting::Text(s)) if s == "use_column" => VariableConflict::UseColumn,
                _ => VariableConflict::Error,
            }
        });
        match mode {
            crate::syntax::VariableConflict::UseVariable => NameConflict::PreferParameter,
            crate::syntax::VariableConflict::UseColumn => NameConflict::PreferColumn,
            crate::syntax::VariableConflict::Error => NameConflict::Error(
                "It could refer to either a PL/pgSQL variable or a table column.",
            ),
        }
    }
    fn record_fields(&self, name: &str) -> Option<Vec<String>> {
        let ns = &self.frame.program.namespace;
        let slot = ns.lookup(self.scope, None, name)?;
        if let Datum::Row(_, fields) = &self.frame.slots[slot] {
            return Some(fields.iter().map(|f| f.name.clone()).collect());
        }
        let layout = ns.layouts.get(&ns.types[slot])?;
        Some(layout.iter().flatten().map(|(name, _)| name.clone()).collect())
    }

    fn resolve(&mut self, path: &[&str]) -> Option<usize> {
        let (slot, member) = match path {
            [name] => self.lookup(None, name, None),
            [label, name] => self.lookup(Some(label), name, None),
            [label, name, field] => self.lookup(Some(label), name, Some(field)),
            _ => None,
        }?;
        // A variable's binding ID is its datum number. Only record members
        // need a lookup table, with IDs beyond the end of the frame.
        let Some(member) = member else { return Some(slot) };
        let key = (slot, member);
        let index = self.members.iter().position(|entry| *entry == key).unwrap_or_else(|| {
            self.members.push(key);
            self.members.len() - 1
        });
        Some(self.frame.slots.len() + index)
    }
    fn value(&self, id: usize) -> error::Result<(SqlType, ScalarValue)> {
        let (slot, field) = self.parameter(id)?;
        let frame = self.frame;
        let ns = &frame.program.namespace;
        let value = &frame.slots[slot];
        let (ty, value) = match field {
            Some(Member::Missing(field)) => {
                let name = ns.parameter_name(slot).ok_or_else(sql_error::invalid_row)?;
                return Err(sql_error::Diagnostic::error(
                    sql_error::SqlState::UNDEFINED_COLUMN,
                    format!(r#"record "{name}" has no field "{field}""#),
                ).into());
            }
            Some(Member::TableOid) => {
                let image = frame.images.as_ref().and_then(|images| images.get(slot))
                    .ok_or_else(sql_error::invalid_row)?;
                (Oid::OID.sql_type(), &image.table_oid)
            }
            Some(Member::Field(index)) => {
                let (_, ty, value) = frame.field(slot, *index)?;
                (ty.clone(), value)
            }
            None if ns.layouts.contains_key(&ns.types[slot]) => {
                let ty = SqlType::composite(ns.types[slot]).ok_or_else(sql_error::invalid_row)?;
                (ty, value)
            }
            None => (
                ns.declared
                    .get(&slot)
                    .cloned()
                    .unwrap_or_else(|| ns.types[slot].sql_type()),
                value,
            ),
        };

        let value = match value {
            Datum::Row(..) | Datum::Named(..) if field.is_none() => {
                frame.composite_parameter(slot)?
            }
            _ => value.scalar()?,
        };
        Ok((ty, value))
    }
    fn name(&self, id: usize) -> error::Result<(usize, String)> {
        let (slot, field) = self.parameter(id)?;
        let (order, name) = self
            .frame
            .program
            .namespace
            .parameter_ref(slot)
            .ok_or_else(sql_error::invalid_row)?;
        Ok((
            order,
            match field {
                Some(Member::Missing(field)) => format!("{name}.{field}"),
                Some(Member::TableOid) => format!("{name}.tableoid"),
                Some(Member::Field(i)) => format!("{name}.{}", self.frame.field(slot, *i)?.0),
                None => name.to_owned(),
            },
        ))
    }
    fn current_of(&self, name: &str) -> error::Result<Option<String>> {
        let ns = &self.frame.program.namespace;
        if let Some(slot) = ns.lookup(self.scope, None, name) {
            if ns.types[slot] == Oid::REFCURSOR {
                return self.frame.portal_name(slot).map(Some);
            }
        }
        Ok(None)
    }
}

impl Locals<'_, '_> {
    fn parameter(&self, id: usize) -> error::Result<(usize, Option<&Member>)> {
        let Some(index) = id.checked_sub(self.frame.slots.len()) else {
            return Ok((id, None));
        };
        let (slot, member) = self.members.get(index).ok_or_else(sql_error::invalid_row)?;
        Ok((*slot, Some(member)))
    }

    fn lookup(&self, label: Option<&str>, name: &str, field: Option<&str>) -> Option<SlotRef> {
        let frame = self.frame;
        let scope = self.scope;
        let ns = &frame.program.namespace;
        if let Some(field) = field {
            let slot = ns.lookup(scope, label, name)?;
            return self.member(slot, field);
        }
        if let Some(slot) = ns.lookup(scope, label, name) {
            if slot < frame.program.inputs && ns.layouts.contains_key(&ns.types[slot]) {
                return Some((slot, None));
            }
            return (ns.types[slot].as_builtin().is_some_and(|ty| !ty.pseudo())
                || ns.declared.contains_key(&slot))
            .then_some((slot, None));
        }
        let slot = ns.lookup(scope, None, label?)?;
        self.member(slot, name)
    }

    fn member(&self, slot: usize, name: &str) -> Option<SlotRef> {
        let member = match self.frame.field_index(slot, name) {
            Some(index) => Member::Field(index),
            None if self.frame.images.as_ref()?.get(slot).is_some() => {
                if name == "tableoid" {
                    Member::TableOid
                } else {
                    Member::Missing(name.to_owned())
                }
            }
            None => return None,
        };
        Some((slot, Some(member)))
    }
}
