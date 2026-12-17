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

//! Explicit lightweight services for expression and executor unit tests.

use crate::{
    registry::ScalarEntry, ExecutionControl, ExecutionServices, FunctionCall, FunctionContext,
    FunctionError,
};
use sql_session::SessionState;
use sql_types::{
    postgres::{
        builtins::ProcedureSignature,
        routines::{NullBehavior, ProcedureKind, ResultCollation, ResultNullability, Volatility},
    },
    Oid,
};
use std::borrow::Cow;
use values::ScalarValue;

struct TestServices;

impl ExecutionServices for TestServices {
    fn creation_namespace(&self) -> Result<Option<&str>, FunctionError> {
        Ok(Some("public"))
    }

    fn client_is_blocked_by(&self, _: u32, _: &[u32]) -> Result<bool, FunctionError> {
        Ok(false)
    }

    fn procedure_label(&self, oid: Oid) -> Result<Cow<'_, str>, FunctionError> {
        Ok(Cow::Owned(oid.0.to_string()))
    }
}

impl ExecutionControl for TestServices {
    fn check(&self) -> Result<(), FunctionError> {
        Ok(())
    }
}

pub fn with_context<T>(test: impl FnOnce(FunctionContext<'_>) -> T) -> T {
    let state = SessionState::new(1);
    let session = state.begin_statement();
    test(FunctionContext {
        session: &session,
        services: &TestServices,
        control: &TestServices,
    })
}

/// Per-thread counters keep parallel test cases isolated from one another.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Counts {
    pub prepare: usize,
    pub lookup: usize,
    /// Entries actually invoked, excluding strict calls skipped for NULL.
    pub invoke: usize,
}

thread_local! {
    static TICKS: std::cell::Cell<i32> = const { std::cell::Cell::new(0) };
    static COUNTS: std::cell::Cell<Counts> = const {
        std::cell::Cell::new(Counts { prepare: 0, lookup: 0, invoke: 0 })
    };
}

pub fn counts() -> Counts {
    COUNTS.get()
}

pub fn reset_counts() {
    COUNTS.set(Counts::default());
    TICKS.set(0);
}

pub(crate) fn record(change: impl FnOnce(&mut Counts)) {
    let mut counts = counts();
    change(&mut counts);
    COUNTS.set(counts);
}

/// Synthetic declarations for testing the extension boundary without
/// installing test-only rows in production databases.
macro_rules! fixtures {
    ($($id:ident = $oid:literal: $name:ident($($argument:ident),*) -> $result:ident, $volatility:ident;)+) => {
        $(pub const $id: Oid = Oid($oid);)+

        #[deny(unreachable_patterns)]
        pub(crate) fn fixture(oid: Oid) -> Option<ScalarEntry> {
            match oid {
                $($id => Some(ScalarEntry {
                    signature: &ProcedureSignature {
                        oid: $id, name: stringify!($name), args: &[$(Oid::$argument),*],
                        result: Oid::$result, kind: ProcedureKind::Function, variadic: Oid::INVALID,
                        null_behavior: NullBehavior::Strict, volatility: Volatility::$volatility,
                        nullability: ResultNullability::Propagate, collation: ResultCollation::FromArguments,
                        comparison: None, executable: true, support_only: false,
                    },
                    implementation: sql_types::postgres::routines::Implementation::Builtin,
                    function: $name,
                }),)+
                _ => None,
            }
        }
    };
}

fixtures! {
    PURE_INCREMENT = 4_000_000_001: pure_increment(INT4) -> INT4, Immutable;
    READ_SETTING = 4_000_000_002: read_setting() -> TEXT, Stable;
    MAYBE_SETTING = 4_000_000_003: maybe_setting(BOOL, TEXT) -> TEXT, Stable;
    VOLATILE_TICK = 4_000_000_004: volatile_tick() -> INT4, Volatile;
}

fn pure_increment(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    let value = call
        .int4(0)?
        .checked_add(1)
        .ok_or(FunctionError::NumericFunctionOverflow)?;
    Ok(ScalarValue::integer(value))
}

fn read_setting(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    let value = call
        .context()
        .session
        .setting("application_name")
        .ok_or(FunctionError::UnknownSetting)?;
    call.text_result(&value)
}

fn maybe_setting(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    if call.value(0)?.as_i64()? == Some(1) {
        read_setting(call)
    } else {
        Ok(call.value(1)?.clone())
    }
}

pub fn ticks() -> i32 {
    TICKS.get()
}

fn volatile_tick(_: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    let next = ticks()
        .checked_add(1)
        .ok_or(FunctionError::NumericFunctionOverflow)?;
    TICKS.set(next);
    Ok(ScalarValue::integer(next))
}
