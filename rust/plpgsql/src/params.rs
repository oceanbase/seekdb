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

type SlotRef = (usize, Option<usize>);

pub(crate) enum Bindings<'a, 'p> {
    Locals(&'a Frame<'p>, Scope),
    Using(Vec<(SqlType, ScalarValue)>),
}

struct Locals<'a, 'p> {
    host: &'a dyn Host,
    frame: &'a Frame<'p>,
    scope: Scope,
    parameters: Vec<SlotRef>,
}

impl Bindings<'_, '_> {
    pub fn bind<T>(&self, host: &dyn Host, f: impl FnOnce(Bind<'_>) -> T) -> T {
        match self {
            Self::Using(values) => f(Bind::Positional(values)),
            Self::Locals(frame, scope) => f(Bind::Named(&mut Locals {
                host,
                frame,
                scope: *scope,
                parameters: Vec::new(),
            })),
        }
    }
}

impl Parameters for Locals<'_, '_> {
    fn conflict(&self) -> NameConflict<'static> {
        let frame = self.frame;
        let mode = frame.program.variable_conflict.unwrap_or_else(|| {
            use crate::syntax::VariableConflict;
            match self
                .host
                .setting("plpgsql.variable_conflict")
            {
                Some(sql_spi::Setting::Text(s)) if s == "use_variable" => {
                    VariableConflict::UseVariable
                }
                Some(sql_spi::Setting::Text(s)) if s == "use_column" => {
                    VariableConflict::UseColumn
                }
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
    fn resolve(&mut self, path: &[&str]) -> Option<usize> {
        let slot = match path {
            [name] => self.lookup(None, name, None),
            [label, name] => self.lookup(Some(label), name, None),
            [label, name, field] => self.lookup(Some(label), name, Some(field)),
            _ => None,
        }?;
        if let Some(id) = self.parameters.iter().position(|s| *s == slot) {
            return Some(id);
        }
        let id = self.parameters.len();
        self.parameters.push(slot);
        Some(id)
    }
    fn value(&self, id: usize) -> error::Result<(SqlType, ScalarValue)> {
        let &(slot, field) = self.parameters.get(id).ok_or_else(sql_error::invalid_row)?;
        let frame = self.frame;
        let ns = &frame.program.namespace;
        let value = &frame.slots[slot];
        let (ty, value) = match field {
            Some(index) => {
                let (_, ty, value) = frame.field(slot, index)?;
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
        let &(slot, field) = self.parameters.get(id).ok_or_else(sql_error::invalid_row)?;
        let (order, name) = self
            .frame
            .program
            .namespace
            .parameter_ref(slot)
            .ok_or_else(sql_error::invalid_row)?;
        Ok((
            order,
            match field {
                Some(i) => format!("{name}.{}", self.frame.field(slot, i)?.0),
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
    fn lookup(&self, label: Option<&str>, name: &str, field: Option<&str>) -> Option<SlotRef> {
        let frame = self.frame;
        let scope = self.scope;
        let ns = &frame.program.namespace;
        if let Some(field) = field {
            let slot = ns.lookup(scope, label, name)?;
            return Some((slot, Some(frame.field_index(slot, field)?)));
        }
        if let Some(slot) = ns.lookup(scope, label, name) {
            if frame.program.result.oid() == Oid::TRIGGER
                && slot < frame.program.inputs
                && ns.layouts.contains_key(&ns.types[slot])
            {
                return Some((slot, None));
            }
            return (ns.types[slot].as_builtin().is_some_and(|ty| !ty.pseudo())
                || ns
                    .declared
                    .get(&slot)
                    .is_some_and(|ty| ty.range_subtype().is_some()))
            .then_some((slot, None));
        }
        let slot = ns.lookup(scope, None, label?)?;
        Some((slot, Some(frame.field_index(slot, name)?)))
    }
}
