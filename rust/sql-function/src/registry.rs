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

//! A single OID lookup chooses an entry point and its calling convention.
//! Never infer an implementation from a name, number of arguments or SQL type.

use crate::builtins::{
    self,
    aggregate::{self, Finalize, Transition, Window},
};
use crate::{BatchFunction, PrepareError};
use sql_types::{
    postgres::{builtins::procedure, routines::Routine},
    Oid,
};

#[derive(Clone, Copy)]
pub(crate) struct ScalarEntry {
    pub(crate) signature: Routine,
    pub(crate) function: BatchFunction,
}

// Only the calling convention is tagged, not the individual function.
#[derive(Clone, Copy)]
enum Entry {
    Scalar(BatchFunction),
    Transition(Transition),
    IntegerTransition(Transition),
    Finalize(Finalize),
    Window(Window),
}

// Bind one batch entry point at catalog lookup. Existing value operations
// run inside the shared argument decoder, including variadic expansion.
macro_rules! batch_entry {
    ($handler:ident) => {
        |info, context, input, output| {
            crate::call::apply_rows(info, context, input, output, builtins::$handler)
        }
    };
}

macro_rules! emit_registry {
    (@entry scalar($handler:ident)) => { Some(Entry::Scalar(batch_entry!($handler))) };
    (@entry integer_transition($handler:ident)) => {
        Some(Entry::IntegerTransition(aggregate::$handler))
    };
    (@entry transition($handler:ident)) => {
        Some(Entry::Transition(aggregate::$handler))
    };
    (@entry final_function($handler:ident)) => {
        Some(Entry::Finalize(aggregate::$handler))
    };
    (@entry window($handler:ident)) => {
        Some(Entry::Window(aggregate::$handler))
    };
    (@entry aggregate) => { None };
    (@entry window) => { None };
    (@entry support) => { None };
    (@entry declaration_only) => { None };
    ($($id:ident = $oid:literal: $name:ident($($arg:ident),*) -> $result:ident
        $(, kind $kind:ident)? $(, variadic $variadic:ident)?
        , null $null:ident, $volatility:ident, $nullable:ident, $entry:ident $(($handler:ident))?
        $(, implementation $implementation:expr)? $(, collation $collation:ident)? $(, operator $op:literal $symbol:tt)*;)+) => {
        // Keep the entry points in declaration order, aligned with PROCEDURES.
        static ENTRIES: [Option<Entry>; procedure::PROCEDURES.len()] = [
            $(emit_registry!(@entry $entry $(($handler))?),)+
        ];
    };
}

sql_types::builtin_procedures!(emit_registry);

pub(crate) struct FunctionRegistry;

impl FunctionRegistry {
    pub(crate) fn scalar(oid: Oid) -> Result<ScalarEntry, PrepareError> {
        let i = procedure::index(oid).ok_or(PrepareError::NoScalarEntry(oid))?;
        // The two arrays share declaration order. Build the bound descriptor
        // once per call site, keeping only the typed handler in the table.
        let function: BatchFunction = match ENTRIES[i] {
            Some(Entry::Scalar(function)) => function,
            Some(Entry::IntegerTransition(_)) => batch_entry!(integer_step),
            _ => return Err(PrepareError::NoScalarEntry(oid)),
        };
        Ok(ScalarEntry {
            signature: procedure::PROCEDURES[i]
                .routine()
                .ok_or(PrepareError::NoScalarEntry(oid))?,
            function,
        })
    }

    pub(crate) fn transition(oid: Oid) -> Option<Transition> {
        match ENTRIES[procedure::index(oid)?] {
            Some(Entry::Transition(entry) | Entry::IntegerTransition(entry)) => Some(entry),
            _ => None,
        }
    }

    pub(crate) fn final_function(oid: Oid) -> Option<Finalize> {
        match ENTRIES[procedure::index(oid)?] {
            Some(Entry::Finalize(entry)) => Some(entry),
            _ => None,
        }
    }

    pub(crate) fn window(oid: Oid) -> Option<Window> {
        match ENTRIES[procedure::index(oid)?] {
            Some(Entry::Window(entry)) => Some(entry),
            _ => None,
        }
    }
}
