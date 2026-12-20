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
use crate::{PrepareError, ScalarFunction};
use sql_types::{
    postgres::builtins::{procedure, ProcedureSignature},
    Oid,
};

pub(crate) struct ScalarEntry {
    pub(crate) implementation: sql_types::postgres::routines::Implementation,
    pub(crate) signature: &'static ProcedureSignature,
    pub(crate) function: ScalarFunction,
}

// Only the calling convention is tagged, not the individual function.
enum Entry {
    Scalar(ScalarEntry),
    Transition(Transition),
    Count(ScalarEntry, Transition),
    Finalize(Finalize),
    Window(Window),
}

macro_rules! emit_registry {
    (@entry $id:ident scalar($handler:ident)) => {
        Some(Entry::Scalar(ScalarEntry {
            signature: const { procedure::signature(procedure::$id).unwrap() },
            implementation: const { procedure::implementation(procedure::$id) },
            function: builtins::$handler,
        }))
    };
    (@entry $id:ident count_transition($handler:ident)) => {
        Some(Entry::Count(ScalarEntry {
            signature: const { procedure::signature(procedure::$id).unwrap() },
            implementation: const { procedure::implementation(procedure::$id) },
            function: builtins::count_step,
        }, aggregate::$handler))
    };
    (@entry $id:ident transition($handler:ident)) => {
        Some(Entry::Transition(aggregate::$handler))
    };
    (@entry $id:ident final_function($handler:ident)) => {
        Some(Entry::Finalize(aggregate::$handler))
    };
    (@entry $id:ident window($handler:ident)) => {
        Some(Entry::Window(aggregate::$handler))
    };
    (@entry $id:ident aggregate) => { None };
    (@entry $id:ident window) => { None };
    (@entry $id:ident support) => { None };
    (@entry $id:ident declaration_only) => { None };
    ($($id:ident = $oid:literal: $name:ident($($arg:ident),*) -> $result:ident
        $(, kind $kind:ident)? $(, variadic $variadic:ident)?
        , null $null:ident, $volatility:ident, $nullable:ident, $entry:ident $(($handler:ident))?
        $(, implementation $implementation:expr)? $(, collation $collation:ident)? $(, operator $op:literal $symbol:tt)*;)+) => {
        #[deny(unreachable_patterns)]
        fn lookup(oid: Oid) -> Option<Entry> {
            #[cfg(any(test, feature = "test-support"))]
            crate::test_support::record(|counts| counts.lookup += 1);
            match oid {
                $(procedure::$id => emit_registry!(@entry $id $entry $(($handler))?),)+
                #[cfg(any(test, feature = "test-support"))]
                _ => crate::test_support::fixture(oid).map(Entry::Scalar),
                #[cfg(not(any(test, feature = "test-support")))]
                _ => None,
            }
        }
    };
}

sql_types::builtin_procedures!(emit_registry);

pub(crate) struct FunctionRegistry;

impl FunctionRegistry {
    pub(crate) fn scalar(oid: Oid) -> Result<ScalarEntry, PrepareError> {
        match lookup(oid) {
            Some(Entry::Scalar(entry) | Entry::Count(entry, _)) => Ok(entry),
            _ => Err(PrepareError::NoScalarEntry(oid)),
        }
    }

    pub(crate) fn transition(oid: Oid) -> Option<Transition> {
        match lookup(oid) {
            Some(Entry::Transition(entry) | Entry::Count(_, entry)) => Some(entry),
            _ => None,
        }
    }

    pub(crate) fn final_function(oid: Oid) -> Option<Finalize> {
        match lookup(oid) {
            Some(Entry::Finalize(entry)) => Some(entry),
            _ => None,
        }
    }

    pub(crate) fn window(oid: Oid) -> Option<Window> {
        match lookup(oid) {
            Some(Entry::Window(entry)) => Some(entry),
            _ => None,
        }
    }
}
