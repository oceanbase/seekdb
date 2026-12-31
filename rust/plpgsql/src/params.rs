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

pub(crate) struct CaseOperand<'a> {
    pub name: &'a str,
    pub ty: SqlType,
    pub value: ScalarValue,
}

pub(crate) enum Bindings<'a, 'p> {
    Locals(&'a Frame<'p>, Scope),
    Case(&'a Frame<'p>, Scope, &'a CaseOperand<'a>),
    Using(Vec<(SqlType, ScalarValue)>),
}

struct Locals<'a, 'p> {
    host: &'a dyn Host,
    frame: &'a Frame<'p>,
    scope: Scope,
    operand: Option<&'a CaseOperand<'a>>,
    members: Vec<(usize, Member)>,
}

impl Bindings<'_, '_> {
    pub fn bind<T>(&self, host: &dyn Host, f: impl FnOnce(Bind<'_>) -> T) -> T {
        let (frame, scope, operand) = match self {
            Self::Using(values) => return f(Bind::Positional(values)),
            Self::Locals(frame, scope) => (*frame, *scope, None),
            Self::Case(frame, scope, operand) => (*frame, *scope, Some(*operand)),
        };
        f(Bind::Named(&mut Locals {
            host,
            frame,
            scope,
            operand,
            members: Vec::new(),
        }))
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

    fn conflict(&self) -> NameConflict<'static> {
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
        if let [name] = path {
            if self.operand.is_some_and(|operand| operand.name == *name) {
                return Some(self.frame.slots.len());
            }
        }
        let (slot, member) = match path {
            [name] => self.lookup(None, name, None),
            [label, name] => self.lookup(Some(label), name, None),
            [label, name, field] => self.lookup(Some(label), name, Some(field)),
            _ => None,
        }?;
        // Only ordinary variables use fixed frame IDs. A CASE operand and
        // record members belong to this binding and follow the frame.
        let Some(member) = member else { return Some(slot) };
        let key = (slot, member);
        let index = self.members.iter().position(|entry| *entry == key).unwrap_or_else(|| {
            self.members.push(key);
            self.members.len() - 1
        });
        Some(self.member_base() + index)
    }
    fn value(&self, id: usize, store: bool) -> error::Result<(SqlType, ScalarValue)> {
        if let Some(operand) = self.case_operand(id) {
            return Ok((operand.ty.clone(), operand.value.clone()));
        }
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
            None if ns.types[slot] == Oid::RECORD => {
                let ty = match value {
                    Datum::Row(_, fields) => SqlType::anonymous_record(
                        fields
                            .iter()
                            .map(|f| (f.name.clone(), f.ty.clone()))
                            .collect(),
                    ),
                    Datum::Named(oid, ..) => SqlType::composite(*oid),
                    _ => None,
                }
                .ok_or_else(sql_error::invalid_row)?;
                (ty, value)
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

        if store && matches!(value, Datum::Named(..) | Datum::Container(..)) {
            let mut layouts = sql_spi::RecordLayouts::default();
            let resolver = self.host.types();
            let payload = value.materialize(resolver, &mut layouts)?;
            if let Some(change) = layouts.storage_change(|oid| resolver.composite_slots(oid))? {
                let value = payload.with_prior_layout(change).map_err(|_| sql_error::invalid_row())?;
                return Ok((ty, value));
            }
        }
        let value = match value {
            Datum::Row(..) | Datum::Named(..) if field.is_none() => {
                frame.composite_parameter(slot)?
            }
            Datum::Named(..) | Datum::Row(..) | Datum::Container(Oid::RECORD, ..) => {
                value.parameter_value(self.host.types(), ty.oid())?
            }
            Datum::Container(_, scalar, layouts) => {
                layouts.validate(|oid| self.host.types().composite_slots(oid))?;
                scalar.clone()
            }
            _ => value.scalar()?,
        };
        Ok((ty, value))
    }
    fn name(&self, id: usize) -> error::Result<(usize, String)> {
        if let Some(operand) = self.case_operand(id) {
            return Ok((id, operand.name.to_owned()));
        }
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
    fn case_operand(&self, id: usize) -> Option<&CaseOperand<'_>> {
        self.operand.filter(|_| id == self.frame.slots.len())
    }

    fn member_base(&self) -> usize {
        self.frame.slots.len() + usize::from(self.operand.is_some())
    }

    fn parameter(&self, id: usize) -> error::Result<(usize, Option<&Member>)> {
        let Some(index) = id.checked_sub(self.member_base()) else {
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
            if ns.layouts.contains_key(&ns.types[slot])
                || matches!(frame.slots[slot], Datum::Named(..) | Datum::Row(..))
            {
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
