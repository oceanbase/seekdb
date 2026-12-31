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

//! All services are borrowed for one execution attempt. A prepared call never
//! captures a session, catalog snapshot or cancellation token.

use crate::FunctionError;
use sql_types::{postgres::routines::SessionFunction, Oid};
use std::borrow::Cow;
use values::ScalarValue;

#[derive(Clone, Copy)]
pub struct FunctionContext<'execution> {
    /// A stored check can name its relation before catalog lookup is available.
    pub relation: Option<(Oid, &'execution str)>,
    /// Present when an internal service is entered from a batch position.
    pub batch_row: Option<(usize, &'execution column_batch::VectorCache)>,
    pub session: &'execution sql_session::StatementSession<'execution>,
    pub services: &'execution dyn ExecutionServices,
    pub control: &'execution dyn ExecutionControl,
}

impl FunctionContext<'_> {
    pub(crate) fn relation_reference(&self, value: &ScalarValue) -> Result<ScalarValue, FunctionError> {
        if let Some((id, name)) = self.relation {
            if value.as_i64().ok().flatten() == Some(id.into()) {
                let label = sql_types::postgres::identifier::quote(name.to_owned());
                return Ok(ScalarValue::binary(label.into_bytes().into()));
            }
        }
        self.services.relation_reference(value)
    }

    /// Native helpers for casts and session settings inside function bodies.
    pub fn call_service(&self, function: SessionFunction, arguments: &[ScalarValue]) -> Result<ScalarValue, FunctionError> {
        self.services.session_value(function, arguments, self).unwrap_or(Err(FunctionError::MissingInput))
    }
}

pub struct SetContext<'a> {
    pub fields: &'a [(String, Oid)],
    /// Array and vector arguments may have the same element type but different storage.
    pub argument_type: &'a dyn Fn(usize) -> Oid,
    pub reserve: &'a mut dyn FnMut(usize) -> bool,
}

pub trait ExecutionServices {
    /// Standalone evaluation has no worker. A session supplies its existing
    /// account for one-row calls outside the executor.
    fn column_cache(&self) -> column_batch::VectorCache {
        column_batch::VectorCache::new(0)
    }
    fn mark_sleeping(&self, _sleeping: bool) {}
    /// Internal native helpers may need session state. SQL expressions,
    /// including stored checks, dispatch bound functions through execute.
    fn session_value(
        &self,
        _function: SessionFunction,
        _arguments: &[ScalarValue],
        _caller: &FunctionContext<'_>,
    ) -> Option<Result<ScalarValue, FunctionError>> {
        None
    }
    fn execute(
        &self, function: SessionFunction, context: &FunctionContext<'_>,
        input: crate::FunctionInput<'_>, output: &mut column_batch::ColumnWriter<'_>,
    ) -> Result<(), FunctionError> {
        input.for_each_row(context.control, output, |position, row| {
            let caller = FunctionContext { batch_row: Some((position, input.cache())), ..*context };
            self.session_value(function, row, &caller).unwrap_or(Err(FunctionError::MissingInput))
        })
    }

    fn call_set(
        &self,
        _function: SessionFunction,
        _arguments: &[ScalarValue],
        _result: &sql_types::SqlType,
        _fields: &[(String, Oid)],
        _argument_type: &dyn Fn(usize) -> Oid,
        _memory: &dyn column_batch::MemoryAccount,
    ) -> Result<crate::SetRows, FunctionError> {
        Err(FunctionError::MissingInput)
    }
    /// Live, non-dropped fields of a named row type in the execution snapshot.
    fn composite_types(&self, _oid: Oid) -> Result<Vec<sql_types::SqlType>, FunctionError> {
        Err(FunctionError::MissingInput)
    }
    fn serial_sequence(&self, _table: &str, _column: &str) -> Result<ScalarValue, FunctionError> {
        Err(FunctionError::MissingInput)
    }
    fn next_value(&self, _oid: Oid) -> Result<i64, FunctionError> {
        Err(FunctionError::MissingInput)
    }
    fn relation_reference(&self, _value: &ScalarValue) -> Result<ScalarValue, FunctionError> {
        Err(FunctionError::MissingInput)
    }
    fn view_definition(
        &self,
        _value: &ScalarValue,
        _pretty: bool,
    ) -> Result<ScalarValue, FunctionError> {
        Err(FunctionError::MissingInput)
    }
    fn date_order(&self) -> sql_types::postgres::DateOrder {
        sql_types::postgres::DateOrder::Mdy
    }
    fn bytea_escape(&self) -> bool {
        false
    }
    fn interval_style(&self) -> &'static str {
        "postgres"
    }
    fn date_style(&self) -> sql_types::postgres::DateStyle {
        sql_types::postgres::DateStyle::Iso
    }
    fn text_search_config(&self) -> sql_types::postgres::SearchConfig {
        sql_types::postgres::SearchConfig::English
    }

    fn max_stack_depth_kb(&self) -> usize {
        2048
    }
    fn time_zone(&self) -> Option<&dyn values::TimestampTimeZone> {
        None
    }
    /// Transaction start, in microseconds since the Unix epoch.
    fn transaction_micros(&self) -> Option<i64> {
        None
    }
    /// A time without a date takes its default offset at transaction start.
    fn current_time_offset(&self) -> Result<i32, FunctionError> {
        let zone = self.time_zone().ok_or(FunctionError::MissingInput)?;
        self.transaction_zone_offset(zone)
    }
    fn transaction_zone_offset(&self, zone: &dyn values::TimestampTimeZone) -> Result<i32, FunctionError> {
        let micros = self.transaction_micros().ok_or(FunctionError::MissingInput)?;
        Ok(zone.offset_at_utc(micros.div_euclid(1_000_000))?)
    }
    fn creation_namespace(&self) -> Result<Option<&str>, FunctionError>;
    fn client_is_blocked_by(&self, client_id: u32, owners: &[u32]) -> Result<bool, FunctionError>;
    fn procedure_label(&self, function_oid: Oid) -> Result<Cow<'_, str>, FunctionError>;
    fn pl_return_context(&self, _oid: Oid) -> Option<String> { None }
}

/// Shared statement limit when no session override is available.
pub const DEFAULT_MEMORY_BUDGET_BYTES: usize = 64 * 1024 * 1024;

pub trait ExecutionControl {
    fn deadline(&self) -> Option<std::time::Instant> { None }

    fn memory_budget_bytes(&self) -> usize {
        DEFAULT_MEMORY_BUDGET_BYTES
    }

    fn sleep(&self, duration: std::time::Duration) -> Result<(), FunctionError> {
        let start = std::time::Instant::now();
        loop {
            self.check()?;
            let remaining = duration.saturating_sub(start.elapsed());
            if remaining.is_zero() { return Ok(()) }
            std::thread::sleep(remaining.min(std::time::Duration::from_millis(10)));
        }
    }
    fn check(&self) -> Result<(), FunctionError>;
}

struct Standalone<'a> {
    transaction_micros: Option<i64>,
    date_order: sql_types::postgres::DateOrder,
    zone: Option<&'a dyn values::TimestampTimeZone>,
}

impl ExecutionServices for Standalone<'_> {
    fn date_order(&self) -> sql_types::postgres::DateOrder { self.date_order }
    fn time_zone(&self) -> Option<&dyn values::TimestampTimeZone> { self.zone }
    fn transaction_micros(&self) -> Option<i64> { self.transaction_micros }

    fn session_value(
        &self, function: SessionFunction, arguments: &[ScalarValue], _caller: &FunctionContext<'_>,
    ) -> Option<Result<ScalarValue, FunctionError>> {
        if let (SessionFunction::CurrentSetting, [name, ..]) = (function, arguments) {
            if name.as_bytes().ok().flatten().is_some_and(|key| key.eq_ignore_ascii_case(b"search_path")) {
                let path = sql_types::postgres::MAINTENANCE_SEARCH_PATH;
                return Some(Ok(ScalarValue::binary(path.as_bytes().to_vec().into())));
            }
        }
        None
    }

    fn creation_namespace(&self) -> Result<Option<&str>, FunctionError> {
        Err(FunctionError::MissingInput)
    }
    fn client_is_blocked_by(&self, _: u32, _: &[u32]) -> Result<bool, FunctionError> {
        Err(FunctionError::MissingInput)
    }
    fn procedure_label(&self, oid: Oid) -> Result<Cow<'_, str>, FunctionError> {
        Ok(sql_types::postgres::routines::procedure_label(oid))
    }
}

impl ExecutionControl for Standalone<'_> {
    fn check(&self) -> Result<(), FunctionError> {
        Ok(())
    }
}

/// Session-independent expressions, such as stored row checks.
pub fn with_standalone_context<T>(run: impl FnOnce(FunctionContext<'_>) -> T) -> T {
    Standalone { transaction_micros: None, date_order: sql_types::postgres::DateOrder::Mdy, zone: None }.run(run)
}

/// Evaluate immutable expressions against the statement's input conventions.
/// Use the same transaction instant as execution, including for relative dates.
pub fn with_input_context<T>(
    date_order: sql_types::postgres::DateOrder, zone: &dyn values::TimestampTimeZone,
    transaction_micros: Option<i64>, run: impl FnOnce(FunctionContext<'_>) -> T,
) -> T {
    Standalone { transaction_micros, date_order, zone: Some(zone) }.run(run)
}

impl Standalone<'_> {
    fn run<T>(&self, run: impl FnOnce(FunctionContext<'_>) -> T) -> T {
        let state = sql_session::SessionState::new(0);
        let session = state.begin_statement();
        run(FunctionContext { relation: None, batch_row: None, session: &session, services: self, control: self })
    }
}
