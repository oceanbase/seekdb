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
    postgres::{builtins::procedure, routines::Routine},
    Oid,
};

#[derive(Clone, Copy)]
pub(crate) struct ScalarEntry {
    pub(crate) signature: Routine,
    pub(crate) function: ScalarFunction,
}

// Only the calling convention is tagged, not the individual function.
#[derive(Clone, Copy)]
enum Entry {
    Scalar(ScalarFunction),
    Transition(Transition),
    IntegerTransition(Transition),
    Finalize(Finalize),
    Window(Window),
}

const COUNT: usize = procedure::PROCEDURES.len();

// Intern the declared Rust entry points at compile time. The key includes
// the calling convention, never the SQL name or the linked function address.
// Only the narrow indices and the occupied prefix are emitted in the server.
struct Registry {
    indices: [u16; COUNT],
    handlers: [Option<Entry>; COUNT + 1],
    len: usize,
}

impl Registry {
    const fn build(declarations: &[(&str, Option<Entry>); COUNT]) -> Self {
        assert!(COUNT < u16::MAX as usize);
        let mut result = Self {
            indices: [0; COUNT],
            handlers: [None; COUNT + 1],
            len: 1, // Slot zero represents declarations with no entry point.
        };
        let mut slots = [usize::MAX; COUNT];
        let mut i = 0;
        while i < COUNT {
            let (key, entry) = declarations[i];
            if entry.is_some() {
                let bytes = key.as_bytes();
                let mut hash = 0usize;
                let mut j = 0;
                while j < bytes.len() {
                    hash = hash.wrapping_mul(31).wrapping_add(bytes[j] as usize);
                    j += 1;
                }
                let mut slot = hash % COUNT;
                loop {
                    let prior = slots[slot];
                    if prior == usize::MAX {
                        slots[slot] = i;
                        result.indices[i] = result.len as u16;
                        result.handlers[result.len] = entry;
                        result.len += 1;
                        break;
                    }
                    if same_key(bytes, declarations[prior].0.as_bytes()) {
                        result.indices[i] = result.indices[prior];
                        break;
                    }
                    slot = (slot + 1) % COUNT;
                }
            }
            i += 1;
        }
        result
    }
}

const fn same_key(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut i = 0;
    while i < left.len() {
        if left[i] != right[i] {
            return false;
        }
        i += 1;
    }
    true
}

macro_rules! emit_registry {
    (@entry scalar($handler:ident)) => { Some(Entry::Scalar(builtins::$handler)) };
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
        const REGISTRY: Registry = Registry::build(&[
            $((stringify!($entry $(($handler))?), emit_registry!(@entry $entry $(($handler))?)),)+
        ]);
    };
}

sql_types::builtin_procedures!(emit_registry);

static HANDLER_IDS: [u16; COUNT] = REGISTRY.indices;
static HANDLERS: [Option<Entry>; REGISTRY.len] = {
    let mut handlers = [None; REGISTRY.len];
    handlers.copy_from_slice(REGISTRY.handlers.split_at(REGISTRY.len).0);
    handlers
};

fn handler(index: usize) -> Option<Entry> {
    HANDLERS[HANDLER_IDS[index] as usize]
}

fn lookup(oid: Oid) -> Option<usize> {
    #[cfg(any(test, feature = "test-support"))]
    crate::test_support::record(|counts| counts.lookup += 1);
    procedure::index(oid)
}

pub(crate) struct FunctionRegistry;

impl FunctionRegistry {
    pub(crate) fn scalar(oid: Oid) -> Result<ScalarEntry, PrepareError> {
        let Some(i) = lookup(oid) else {
            #[cfg(any(test, feature = "test-support"))]
            if let Some(entry) = crate::test_support::fixture(oid) {
                return Ok(entry);
            }
            return Err(PrepareError::NoScalarEntry(oid));
        };
        // The two arrays share declaration order. Build the bound descriptor
        // once per call site, keeping only the typed handler in the table.
        let function: ScalarFunction = match handler(i) {
            Some(Entry::Scalar(function)) => function,
            Some(Entry::IntegerTransition(_)) => builtins::integer_step,
            _ => return Err(PrepareError::NoScalarEntry(oid)),
        };
        Ok(ScalarEntry {
            signature: procedure::PROCEDURES[i].routine().ok_or(PrepareError::NoScalarEntry(oid))?,
            function,
        })
    }

    pub(crate) fn transition(oid: Oid) -> Option<Transition> {
        match handler(lookup(oid)?) {
            Some(Entry::Transition(entry) | Entry::IntegerTransition(entry)) => Some(entry),
            _ => None,
        }
    }

    pub(crate) fn final_function(oid: Oid) -> Option<Finalize> {
        match handler(lookup(oid)?) {
            Some(Entry::Finalize(entry)) => Some(entry),
            _ => None,
        }
    }

    pub(crate) fn window(oid: Oid) -> Option<Window> {
        match handler(lookup(oid)?) {
            Some(Entry::Window(entry)) => Some(entry),
            _ => None,
        }
    }
}
