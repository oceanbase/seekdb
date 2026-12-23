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

//! JSON transition state. Text preserves every pair in arrival order. Binary
//! output normalizes only at finalization, after any uniqueness checks.
use crate::memory::Reservation;
use crate::plan::AggregateExpr;
use crate::MemoryLimit;
use scalar::{Error, EvalContext};
use sql_error::{Diagnostic, SqlState};
use sql_types::{postgres::routines::SessionFunction, Oid, RowLayout};
use std::collections::HashSet;
use values::ScalarValue;

#[derive(Default)]
pub(super) struct Accumulator {
    body: String,
    keys: HashSet<String>,
    pub(super) last_key: Option<ScalarValue>,
}

impl Accumulator {
    pub(super) fn push<E: From<Error> + From<MemoryLimit>>(
        &mut self,
        expr: &AggregateExpr,
        row: &[ScalarValue],
        layout: &RowLayout,
        eval: EvalContext<'_>,
        memory: &mut Reservation<'_>,
    ) -> Result<(), E> {
        let AggregateExpr::JsonAgg { kind, key, slot, structured, .. } = expr else {
            return Err(Error::InvalidProgram.into());
        };
        let value = row.get(slot.0).ok_or(Error::InvalidRow)?;
        let services = eval.functions.services;
        let skip = kind.strict && value.is_null();
        if let Some(key) = key {
            let field = row.get(key.0).ok_or(Error::InvalidRow)?;
            if field.is_null() {
                let (state, message) = if kind.binary {
                    (SqlState::INVALID_PARAMETER_VALUE, "field name must not be null")
                } else {
                    (SqlState::NULL_VALUE_NOT_ALLOWED, "null value not allowed for object key")
                };
                return Err(Error::Function(Box::new(Diagnostic::error(state, message))).into());
            }
            if skip && !kind.unique { return Ok(()); }
            let oid = layout.column(key.0).ok_or(Error::InvalidRow)?.sql_type.base_type().oid();
            let name = services.call(SessionFunction::JsonKey(oid), std::slice::from_ref(field)).map_err(Error::from)?;
            let bytes = name.as_bytes().map_err(Error::from)?.ok_or(Error::InvalidRow)?;
            let quoted = std::str::from_utf8(bytes).map_err(|_| Error::InvalidText)?;
            // A skipped NULL pair still claims its key in WITH UNIQUE KEYS.
            if kind.unique {
                memory.grow(quoted.len() + size_of::<String>())?;
                if !self.keys.insert(quoted.to_owned()) {
                    let mut message = String::from("duplicate JSON object key value");
                    if !kind.binary {
                        message.push_str(": ");
                        message.push_str(quoted);
                    }
                    return Err(Error::Function(Box::new(Diagnostic::error(
                        SqlState::DUPLICATE_JSON_OBJECT_KEY_VALUE, message,
                    ))).into());
                }
            }
            if skip { return Ok(()); }
            memory.grow(quoted.len() + 5)?;
            if !self.body.is_empty() { self.body.push_str(", "); }
            self.body.push_str(quoted);
            self.body.push_str(" : ");
        } else {
            if skip { return Ok(()); }
            if !self.body.is_empty() {
                self.body.push_str(", ");
                if *structured && !value.is_null() && !kind.binary {
                    self.body.push_str("\n ");
                }
            }
        }
        let ty = layout.column(slot.0).ok_or(Error::InvalidRow)?.sql_type.base_type().oid();
        let rendered = services.call(SessionFunction::ToJson(Some(ty)), std::slice::from_ref(value))
            .map_err(Error::from)?;
        let bytes = rendered.as_bytes().map_err(Error::from)?.unwrap_or(b"null");
        let item = std::str::from_utf8(bytes).map_err(|_| Error::InvalidText)?;
        memory.grow(item.len() + 4)?;
        self.body.push_str(item);
        Ok(())
    }

    pub(super) fn finish(&self, expr: &AggregateExpr) -> Result<ScalarValue, Error> {
        let AggregateExpr::JsonAgg { kind, .. } = expr else { return Err(Error::InvalidProgram) };
        let out = if kind.object { format!("{{ {} }}", self.body) } else { format!("[{}]", self.body) };
        scalar::postgres_input(out, if kind.binary { Oid::JSONB } else { Oid::JSON }, -1)
    }
}
