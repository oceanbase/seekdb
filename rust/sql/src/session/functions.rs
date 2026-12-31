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

use crate::{relation_names::ProcedureLabels, SelectColumn};
use executor::ExecContext;
use physical_expr::{EvalContext, ExecControl, ExpressionState};
use sql_function::{ExecutionServices, FunctionContext, FunctionError};
use sql_types::Oid;
use std::borrow::Cow;
use std::sync::{atomic::{AtomicU64, Ordering}, Arc};
use std::time::Instant;
use super::{system_view, Access, Key, Session, SessionSettings};
use sql_error::{Diagnostic, SqlState};
use sql_types::postgres::{Encoding, routines::SessionFunction};
use std::cell::{OnceCell, RefCell};
use values::ScalarValue;

mod format;
mod hash_partition;
mod input;
mod wasm;
mod json;
mod populate;
pub(super) use json::json_value;
mod privilege;
mod large_object;
pub(super) use large_object::Descriptors;
mod range;
mod sequence;

// Keep a single source and a byte position, including the empty field
// after a trailing delimiter. Only the array form collects all elements.
fn split_text(input: &ScalarValue, delimiter: &ScalarValue, rest: &[ScalarValue],
    charge: Option<Box<dyn column_batch::CapacityReservation>>)
    -> error::Result<impl Iterator<Item = Option<String>> + use<>> {
    let input = if input.is_null() { String::new() } else { text_arg(input)?.to_owned() };
    let delimiter = (!delimiter.is_null()).then(|| text_arg(delimiter)).transpose()?.map(str::to_owned);
    let null = rest.first().filter(|arg| !arg.is_null()).map(text_arg).transpose()?.map(str::to_owned);
    let mut start = (!input.is_empty()).then_some(0);
    let mut source = start.map(|_| (input, delimiter, null, charge));
    Ok(std::iter::from_fn(move || {
        let position = start.take()?;
        let (input, delimiter, null, _) = source.as_ref()?;
        let remaining = &input[position..];
        let part = match delimiter.as_deref() {
            None => {
                let width = remaining.chars().next()?.len_utf8();
                start = (width < remaining.len()).then_some(position + width);
                &remaining[..width]
            }
            Some("") => remaining,
            Some(separator) => match remaining.split_once(separator) {
                None => remaining,
                Some((part, _)) => {
                    start = Some(position + part.len() + separator.len());
                    part
                }
            },
        };
        let result = (Some(part) != null.as_deref()).then(|| part.to_owned());
        // A portal can suspend after precisely the last field without
        // asking the iterator for EOF. Release its input at that point.
        if start.is_none() { source = None; }
        Some(result)
    }))
}

fn unnest_values(raw: &ScalarValue, array_type: Oid) -> Result<Vec<ScalarValue>, physical_expr::Error> {
    let Some(raw) = raw.as_bytes()? else { return Ok(Vec::new()) };
    let raw = std::str::from_utf8(raw).map_err(|_| physical_expr::Error::InvalidText)?;
    let array = sql_types::postgres::Array::parse(raw, array_type).ok_or(physical_expr::Error::InvalidText)?;
    let element = array_type.array_element().ok_or(physical_expr::Error::TypeMismatch)?;
    let mut values = Vec::with_capacity(array.elements.len());
    for item in array.elements {
        let value = match (element, item) {
            (_, None) => ScalarValue::NULL,
            (Oid::BYTEA | Oid::UUID | Oid::FLOAT4 | Oid::FLOAT8 | Oid::BOOL | Oid::NUMERIC
                | Oid::TID | Oid::XID | Oid::DATE | Oid::TIME | Oid::TIMESTAMP | Oid::TIMESTAMPTZ, Some(v)) =>
                physical_expr::array_element(&v, element)?,
            (Oid::INT2 | Oid::INT4 | Oid::INT8 | Oid::OID | Oid::REGTYPE | Oid::REGCLASS, Some(v)) =>
                ScalarValue::bigint(v.parse().map_err(|_| physical_expr::Error::InvalidText)?),
            (_, Some(v)) => system_view::text(v),
        };
        values.push(value);
    }
    Ok(values)
}

fn text_arg(value: &ScalarValue) -> error::Result<&str> {
    let bytes = value.as_bytes().map_err(physical_expr::Error::from)?.ok_or_else(sql_error::invalid_row)?;
    std::str::from_utf8(bytes).map_err(|_| sql_error::invalid_row())
}

fn oid_arg(value: &ScalarValue) -> error::Result<catalog::Oid> {
    let id = value.as_i64().map_err(physical_expr::Error::from)?.ok_or_else(sql_error::invalid_row)?;
    Ok(catalog::Oid(id as u32))
}

fn pad_text(input: &str, width: usize, fill: &str, left: bool) -> error::Result<ScalarValue> {
    use crate::system_view::text;
    if let Some((end, _)) = input.char_indices().nth(width) {
        return Ok(text(&input[..end]));
    }
    let count = input.chars().count();
    if width == count || fill.is_empty() {
        return Ok(text(input));
    }
    // PostgreSQL bounds its allocation by the maximum UTF-8 character size.
    let too_long = || Diagnostic::error(SqlState::PROGRAM_LIMIT_EXCEEDED, "requested length too large");
    if width > ((1 << 30) - 1 - 4) / 4 {
        return Err(too_long().into());
    }
    let missing = width - count;
    let mut result = String::new();
    result.try_reserve(input.len() + missing).map_err(|_| too_long())?;
    if !left { result.push_str(input); }
    result.extend(fill.chars().cycle().take(missing));
    if left { result.push_str(input); }
    Ok(text(result))
}

fn quote_value(value: &str) -> String {
    let escaped = value.replace('\'', "''");
    if escaped.contains('\\') {
        format!("E'{}'", escaped.replace('\\', "\\\\"))
    } else {
        format!("'{escaped}'")
    }
}

fn format_values(pattern: &ScalarValue, values: &[ScalarValue]) -> error::Result<ScalarValue> {
    let args = values.iter().map(|value| {
        (!value.is_null()).then(|| text_arg(value)).transpose()
    }).collect::<error::Result<Vec<_>>>()?;
    Ok(system_view::text(format::format_sql(text_arg(pattern)?, &args)?))
}

// Stored index expressions have no caller session. Only the effective role,
// fixed maintenance settings and pure formatting are available here.
pub(crate) struct StoredCalls<'a>(pub Option<&'a str>);

impl ExecutionServices for StoredCalls<'_> {
    fn session_value(&self, function: SessionFunction, args: &[ScalarValue], _caller: &FunctionContext<'_>)
        -> Option<Result<ScalarValue, FunctionError>> {
        Some(match (function, args) {
            (SessionFunction::User, []) => self.0.map(system_view::text).ok_or(FunctionError::MissingInput),
            (SessionFunction::CurrentSetting, [name, ..]) => name.as_bytes()
                .map_err(FunctionError::from)
                .and_then(|key| key.filter(|key| key.eq_ignore_ascii_case(b"search_path"))
                    .map(|_| system_view::text(sql_types::postgres::MAINTENANCE_SEARCH_PATH))
                    .ok_or(FunctionError::MissingInput)),
            (SessionFunction::Format, [pattern, values @ ..]) =>
                format_values(pattern, values).map_err(|_| FunctionError::InvalidText),
            _ => Err(FunctionError::MissingInput),
        })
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


fn backend_ids(array: &str) -> error::Result<Vec<u32>> {
    let items = array
        .trim()
        .strip_prefix('{')
        .and_then(|s| s.strip_suffix('}'))
        .ok_or_else(|| {
            error::Error::from(sql_error::Diagnostic::error(
                sql_error::SqlState::INVALID_TEXT_REPRESENTATION,
                "invalid input syntax for integer",
            ))
        })?;
    if items.trim().is_empty() {
        return Ok(Vec::new());
    }
    items
        .split(',')
        .map(|id| {
            id.trim().parse::<i32>().map(|id| id as u32).map_err(|_| {
                error::Error::from(sql_error::Diagnostic::error(
                    sql_error::SqlState::INVALID_TEXT_REPRESENTATION,
                    "invalid input syntax for integer",
                ))
            })
        })
        .collect()
}

fn size_pretty(bytes: i64) -> String {
    let mut size = bytes.unsigned_abs();
    if size < 10 * 1024 {
        return format!("{bytes} bytes");
    }
    // Keep one extra bit for rounding at the selected unit.
    let sign = if bytes < 0 { "-" } else { "" };
    size >>= 9;
    for unit in ["kB", "MB", "GB", "TB", "PB"] {
        if size < 20 * 1024 - 1 || unit == "PB" {
            return format!("{sign}{} {unit}", size.div_ceil(2));
        }
        size >>= 10;
    }
    unreachable!()
}

#[derive(Clone)]
enum ViewFilter {
    Cached(Arc<super::ReadPlan>),
    Observed(std::rc::Rc<super::ViewFilters>, usize),
}

// Each execution attempt owns its changes, including retries after a write
// conflict. Only a successful statement publishes changes to the session.
mod routine;
pub(crate) type AttemptSettings = RefCell<Option<Box<SessionSettings>>>;

/// A portal owns its guest instances across service borrows. No caller,
/// statement context or writable buffer can survive suspension here.
#[derive(Default)]
pub(super) struct GuestInstances(std::collections::BTreeMap<Oid, wasm::BoundExecution>);

/// Retain only the last namespace used by this execution attempt. Other
/// settings can change without invalidating the procedure name index.
struct PendingLabels {
    path: Vec<String>,
    user: String,
    labels: Arc<ProcedureLabels>,
}

pub(super) struct Calls<'a> {
    session: &'a Session,
    access: &'a Access<'a>,
    statement: sql_session::StatementSession<'a>,
    clock: crate::temporal::StatementClock,
    names: crate::RelationNames<'a>,
    wasm: RefCell<std::collections::BTreeMap<Oid, wasm::BoundExecution>>,
    counters: RefCell<std::collections::BTreeMap<Oid, catalog::SequenceCounter>>,
    control: ExecControl<'a>,
    expressions: ExpressionState,
    namespace: OnceCell<Option<String>>,
    labels: OnceCell<Arc<ProcedureLabels>>,
    pending_labels: RefCell<Option<PendingLabels>>,
    service_error: RefCell<Option<error::Error>>,
    pending: AttemptSettings,
    shared: Option<&'a AttemptSettings>,
    checks: Option<&'a RefCell<crate::rows::DeferredChecks>>,
    schema: RefCell<Option<ScalarValue>>,
    // Scoped to this execution attempt and its catalog snapshot.
    domain_checks: RefCell<std::collections::BTreeMap<sql_types::postgres::Oid, std::sync::Arc<[catalog::Check]>>>,
    view_filters: RefCell<std::collections::BTreeMap<Oid, ViewFilter>>,
    comparisons: RefCell<std::collections::BTreeMap<Oid, Arc<physical_expr::PhysicalExpr>>>,
    returned_records: RefCell<super::record::RecordCasts>,
    record_fields: RefCell<std::collections::BTreeMap<sql_types::postgres::Oid, std::sync::Arc<[sql_types::SqlType]>>>,
    config: OnceCell<std::sync::Arc<variables::instance::Snapshot>>,
}

/// Type input can recurse through records, domains and JSON fields. Keep
/// callback state on this invocation, never on the shared statement.
struct TypeInput<'call, 'session> {
    calls: &'call Calls<'session>,
    control: &'call dyn sql_function::ExecutionControl,
    batch_row: Option<(usize, &'call column_batch::VectorCache)>,
}

impl TypeInput<'_, '_> {
    fn invoke(&self, function: SessionFunction, arguments: &[ScalarValue]) -> error::Result<ScalarValue> {
        self.calls.invoke_at(function, arguments, self.control, self.batch_row)
    }
}

impl<'a> Calls<'a> {
    fn type_input(&self) -> TypeInput<'_, 'a> {
        TypeInput { calls: self, control: &self.control, batch_row: None }
    }

    pub(super) fn new(session: &'a Session, access: &'a Access<'a>) -> Self {
        Self {
            session,
            access,
            statement: session.state.begin_statement(),
            clock: session.statement_clock(),
            names: crate::RelationNames::new(access),
            wasm: RefCell::default(),
            counters: RefCell::default(),
            control: ExecControl::default(),
            expressions: ExpressionState::default(),
            namespace: OnceCell::new(),
            labels: OnceCell::new(),
            pending_labels: RefCell::default(),
            service_error: RefCell::new(None),
            pending: RefCell::default(),
            shared: None,
            checks: None,
            schema: RefCell::default(),
            domain_checks: RefCell::default(),
            view_filters: RefCell::default(),
            comparisons: RefCell::default(),
            returned_records: RefCell::default(),
            record_fields: RefCell::default(),
            config: OnceCell::new(),
        }
    }

    pub(super) fn attempt(&self) -> &AttemptSettings { self.pending() }

    pub(super) fn with_settings(mut self, settings: &'a AttemptSettings) -> Self {
        self.shared = Some(settings);
        self
    }

    pub(super) fn restrict_search_path(&self) {
        let mut settings = self.session.execution_settings().clone();
        let path = variables::Value::Text(sql_types::postgres::MAINTENANCE_SEARCH_PATH.into());
        settings.assign(Key::SearchPath, Some(path), true, true);
        *self.pending().borrow_mut() = Some(Box::new(settings));
    }

    pub(super) fn observe_views(&self, filters: &std::rc::Rc<super::ViewFilters>) {
        let mut cache = self.view_filters.borrow_mut();
        for (oid, index) in filters.inputs() {
            cache.insert(oid, ViewFilter::Observed(filters.clone(), index));
        }
    }

    pub(super) fn with_checks(mut self, checks: &'a RefCell<crate::rows::DeferredChecks>) -> Self {
        self.checks = Some(checks);
        self
    }

    /// Resolve output labels and validate composite values while this
    /// delivery's snapshot and pending settings are still live.
    pub(super) fn deliver(
        &self, columns: &[crate::SelectColumn], layout: &sql_types::RowLayout,
        chunk: &column_batch::DataChunk, row: &mut Vec<ScalarValue>, binary: bool,
        emit: &mut super::RowReceiver<'_>,
    ) -> error::Result<()> {
        let output = self.output_columns(columns, |slot| {
            chunk.rows().iter(chunk.physical_len()).map(move |position| {
                let value = chunk.columns()[slot].read(&layout.columns()[slot].sql_type, position)?;
                Ok(Cow::Owned(value))
            })
        })?;
        let mut names = super::ObjectNames::new(Some(super::Labels::Live(self.access)));
        names.binary_cursor = binary;
        names.pending = Some(self.attempt());
        for position in chunk.rows().iter(chunk.physical_len()) {
            chunk.row(layout, position, row).map_err(physical_expr::Error::from)?;
            emit(&output, Some(row.get(..columns.len()).ok_or_else(sql_error::invalid_row)?), names)?;
        }
        row.clear();
        Ok(())
    }

    /// Deliver batches through the same execution path for SELECT and ANALYZE.
    /// Return the block count only when a single-copy worker ran the plan.
    pub(super) fn run_read(
        &self,
        plan: &super::ReadPlan,
        parameters: &[ScalarValue],
        control: ExecContext<'_>,
        mode: super::parallel::Mode,
        mut deliver: impl FnMut(&column_batch::DataChunk) -> error::Result<()>,
    ) -> error::Result<Option<u64>> {
        use super::parallel::Mode;

        let limit = super::OUTPUT_BATCH_ROWS;
        if let Mode::SingleCopy = mode {
            if let Some((chunk, reads)) =
                self.session.gather(self.access, plan, parameters, control)?
            {
                deliver(&chunk)?;
                return Ok(Some(reads));
            }
        }
        let _leader = (mode != Mode::Serial).then(|| self.session.parallel_leader());
        self.evaluate(|eval| {
            plan.execute(parameters, self.access, control, eval, |mut batches| {
                let mut demand = batches.initial_demand(limit);
                let mut chunk = column_batch::DataChunk::default();
                while batches.next(demand, &mut chunk)? {
                    deliver(&chunk)?;
                    demand = limit;
                }
                Ok(())
            })
        })?;
        Ok(None)
    }

    pub(super) fn resume<T>(
        &self,
        guests: &mut GuestInstances,
        run: impl FnOnce(physical_expr::EvalContext<'_>) -> error::Result<T>,
    ) -> error::Result<T> {
        for guest in guests.0.values() {
            guest.revalidate(self)?;
        }
        self.wasm.replace(std::mem::take(&mut guests.0));
        let result = self.evaluate(run)?;
        guests.0 = self.wasm.take();
        Ok(result)
    }

    pub(super) fn evaluate<T>(
        &self,
        run: impl FnOnce(physical_expr::EvalContext<'_>) -> error::Result<T>,
    ) -> error::Result<T> {
        let notice = |message| self.session.function_notice(message);
        run(EvalContext { notice: Some(&notice), ..self.context() })
            .map_err(|error| self.execution_error(error))
    }

    fn context(&self) -> EvalContext<'_> {
        let functions = FunctionContext {
            relation: None,
            batch_row: None,
            session: &self.statement,
            services: self,
            control: &self.control,
        };
        EvalContext {
            generic_plan: self.session.force_generic_plan(),
            statement_timestamp: Some(self.session.transaction_timestamp),
            ..EvalContext::new(functions, &self.expressions, self.control)
        }
    }

    // sql-function cannot depend on catalog or error. Recover the original
    // diagnostic at the boundary of the execution attempt.
    fn service_failure(&self, error: error::Error) -> FunctionError {
        self.service_error.borrow_mut().get_or_insert(error);
        FunctionError::Service
    }

    pub(super) fn execution_error(&self, error: error::Error) -> error::Error {
        self.service_error.take().unwrap_or(error)
    }

    fn procedure_labels(&self) -> error::Result<Cow<'_, Arc<ProcedureLabels>>> {
        // A changed namespace can require qualifying a previously visible name.
        let pending = self.pending().borrow();
        if let Some(settings) = pending.as_deref() {
            if let Some(cached) = self.pending_labels.borrow().as_ref() {
                if cached.path == settings.search_path() && cached.user == settings.current_user() {
                    return Ok(Cow::Owned(cached.labels.clone()));
                }
            }
            let resolver = self.access.runtime_resolver(Some(settings))?;
            let labels = Arc::new(ProcedureLabels::load(resolver)?);
            self.pending_labels.replace(Some(PendingLabels {
                path: settings.search_path().to_vec(),
                user: settings.current_user().to_owned(),
                labels: labels.clone(),
            }));
            return Ok(Cow::Owned(labels));
        }
        if let Some(labels) = self.labels.get() {
            return Ok(Cow::Borrowed(labels));
        }
        let labels = ProcedureLabels::load(self.access.resolver()?)?;
        Ok(Cow::Borrowed(self.labels.get_or_init(|| Arc::new(labels))))
    }

    /// Only a non-null regproc value sent in this batch needs display names.
    /// The prepared metadata and reusable plan columns never retain the map.
    pub(super) fn output_columns<'columns, 'value, I>(
        &self,
        columns: &'columns [SelectColumn],
        values: impl Fn(usize) -> I,
    ) -> error::Result<Cow<'columns, [SelectColumn]>>
    where
        I: Iterator<Item = Result<Cow<'value, ScalarValue>, physical_expr::Error>>,
    {
        self.returned_records.borrow().validate_live(self.access)?;
        let mut output = Cow::Borrowed(columns);
        for (index, column) in columns.iter().enumerate() {
            let ty = column.descriptor.sql_type.base_type();
            if ty.is_composite() || ty.record_element().is_some() {
                for value in values(index) {
                    if let Some(bytes) = value?.as_bytes().map_err(physical_expr::Error::from)? {
                        physical_expr::record::check_stored(bytes)?;
                    }
                }
            }
            if column.descriptor.sql_type.oid() == Oid::REGPROC {
                for value in values(index) {
                    if !value?.is_null() {
                        output.to_mut()[index].procedure_labels = Some(self.procedure_labels()?.into_owned());
                        break;
                    }
                }
            }
        }
        Ok(output)
    }

    fn pending(&self) -> &RefCell<Option<Box<SessionSettings>>> {
        self.shared.or(self.access.statement_settings).unwrap_or(&self.pending)
    }

    // The statement owner publishes shared settings after checks and commit.
    // Other callers take the changes owned by this evaluation.
    pub(super) fn changes(self) -> Option<Box<SessionSettings>> {
        self.pending.into_inner()
    }

    fn setting(&self, key: Key, settings: &SessionSettings) -> ScalarValue {
        let snapshot = self.config.get_or_init(|| self.session.config.snapshot());
        let value =
            Session::effective_parameter(key, &snapshot.effective, settings, self.access.owner);
        system_view::text(key.show(&value))
    }

    pub(super) fn check_domain(&self, domain: Oid, value: &ScalarValue) -> error::Result<()> {
        self.invoke_at(SessionFunction::DomainInput(domain, None), std::slice::from_ref(value), &self.control, None)?;
        Ok(())
    }

    fn invoke_at(
        &self, function: SessionFunction, arguments: &[ScalarValue],
        control: &dyn sql_function::ExecutionControl,
        batch_row: Option<(usize, &column_batch::VectorCache)>,
    ) -> error::Result<ScalarValue> {
        use SessionFunction::*;
        use sql_types::postgres::Oid;
        use system_view::text;
        match (function, arguments) {
            (ObjectName(kind), [id]) =>{let id=id.as_i64().ok().flatten().ok_or_else(||sql_error::invalid_row())?;
Ok(text(self.access.runtime_resolver(self.pending().borrow().as_deref())?.object_name(kind, Oid(id as u32))?))
            }
            (TransactionTimestamp, []) => Ok(ScalarValue::bigint(
                self.session.transaction_timestamp - sql_types::postgres::timestamp::UNIX_OFFSET,
            )),
            (ObjectId(ty @ (Oid::REGOPER | Oid::REGOPERATOR | Oid::REGCOLLATION | Oid::REGDATABASE | Oid::REGDICTIONARY)), [name]) => {
                Ok(ScalarValue::bigint(binding::registered_object(self.access.runtime_resolver(self.pending().borrow().as_deref())?, ty, text_arg(name)?)?.into()))
            }
            (ToRegtype | ToRegtypemod | ToRegprocedure | ToRegproc | ToObject(_), [name]) => {
                let raw = text_arg(name)?.trim();
                let pending = self.pending().borrow();
                let resolver = self.access.runtime_resolver(pending.as_deref())?;
                let catalog = binding::state::Binder::simple(resolver);
                let lookup = || -> error::Result<ScalarValue> {
                    if let ToObject(ty) = function {
                        return Ok(ScalarValue::bigint(binding::registered_object(resolver, ty, raw)?.into()));
                    }
                    if !matches!(function, ToRegtypemod) {
                        if raw == "-" { return Ok(ScalarValue::bigint(0)); }
                        if let Ok(oid) = raw.parse::<u32>() { return Ok(ScalarValue::bigint(oid.into())); }
                    }
                    let value = match function {
                        ToRegproc => {
                            let Some((schema, name)) = parser::postgres_object_name(raw) else {
                                return Ok(ScalarValue::NULL);
                            };
                            match resolver.procedure_oids(schema.as_deref(), &name)?.as_slice() {
                                [oid] => i64::from(*oid),
                                _ => return Ok(ScalarValue::NULL),
                            }
                        }
                        ToRegprocedure => binding::procedure_input(&catalog, raw)?.into(),
                        _ => {
                            let (oid, typmod) = binding::input_type(&catalog, raw)?;
                            if matches!(function, ToRegtypemod) { typmod.into() } else { oid.into() }
                        }
                    };
                    Ok(ScalarValue::bigint(value))
                };
                // A bad name or signature is a soft failure. Storage and
                // permission errors must still abort the statement.
                lookup().or_else(|error| {
                    if matches!(error.downcast_ref::<catalog::Error>(), Some(catalog::Error::SchemaNotFound))
                        || error.downcast_ref::<Diagnostic>().is_some_and(|d| matches!(d.state,
                            SqlState::UNDEFINED_OBJECT | SqlState::UNDEFINED_FUNCTION | SqlState::INVALID_SCHEMA_NAME
                            | SqlState::AMBIGUOUS_FUNCTION | SqlState::INVALID_TEXT_REPRESENTATION | SqlState::SYNTAX_ERROR | SqlState::INVALID_PARAMETER_VALUE))
                    {
                        Ok(ScalarValue::NULL)
                    } else {
                        Err(error)
                    }
                })
            }
            (ObjectId(Oid::REGCLASS), [name]) => {
                let oid = binding::catalog::regclass_input(self.access.runtime_resolver(self.pending().borrow().as_deref())?, text_arg(name)?)?;
                Ok(ScalarValue::bigint(oid.into()))
            }
            (ObjectId(Oid::REGTYPE), [name]) => {
                let pending = self.pending().borrow();
                let catalog = binding::state::Binder::simple(self.access.runtime_resolver(pending.as_deref())?);
                Ok(ScalarValue::bigint(binding::regtype_input(&catalog, text_arg(name)?)?.into()))
            }
            (ObjectId(_) | ToRegclass | ToRegnamespace | ToRegrole, [raw]) =>{let raw=raw.as_bytes().ok().flatten().ok_or_else(||sql_error::invalid_row())?;

                let raw = std::str::from_utf8(raw).map_err(|_| sql_error::invalid_row())?.trim();
                if matches!(function, ObjectId(_) | ToRegrole | ToRegnamespace | ToRegclass) {
                    if raw == "-" { return Ok(ScalarValue::bigint(0)); }
                    if let Ok(n) = raw.parse::<u32>() { return Ok(ScalarValue::bigint(n.into())); }
                }
                // regrolein accepts punctuation inside an unquoted name.
                // A quote only delimits an identifier at the start of a component.
                let parsed = if matches!(function, ObjectId(Oid::REGROLE) | ToRegrole)
                    && !raw.is_empty() && !raw.starts_with('"') && !raw.contains(['.', ' ', '\t', '\r', '\n'])
                {
                    Some((None, raw.to_ascii_lowercase()))
                } else {
                    parser::postgres_object_name(raw)
                };
                let Some((schema, name)) = parsed else {
                    return if matches!(function, ObjectId(_)) { Err(sql_error::syntax()) } else { Ok(ScalarValue::NULL) };
                };
                let pending = self.pending().borrow();
                let resolver = self.access.runtime_resolver(pending.as_deref())?;
                if matches!(function, ObjectId(sql_types::postgres::Oid::REGPROC)) {
                    let binder = binding::state::Binder::simple(resolver);
                    return Ok(ScalarValue::bigint(binding::procedure_name_input(&binder, raw)?.into()));
                }
                if matches!(function, ObjectId(Oid::REGROLE) | ToRegrole) {
                    let id = if schema.is_some() { None } else { resolver.role_oid(&name)? };
                    if id.is_none() && matches!(function, ObjectId(_)) {
                        return Err(catalog::Error::MissingMember("role", name).into());
                    }
                    return Ok(id.map_or(ScalarValue::NULL, |id| ScalarValue::bigint(id.into())));
                }
                let namespace = matches!(function, ObjectId(sql_types::postgres::Oid::REGNAMESPACE) | ToRegnamespace);
                let id = if namespace {
                    if schema.is_some() { None } else { resolver.namespace_oid(&name)? }
                } else {
                    resolver.relation(catalog::TableName { schema: schema.as_deref().unwrap_or_default(), table: &name })?
                        .map(|r| r.oid())
                };
                if id.is_none() && matches!(function, ObjectId(_)) {
                    let (code, kind) = if namespace { (SqlState::INVALID_SCHEMA_NAME, "schema") }
                        else { (SqlState::UNDEFINED_TABLE, "relation") };
                    return Err(Diagnostic::error(code, format!("{kind} \"{name}\" does not exist")).into());
                }
                Ok(id.map_or(ScalarValue::NULL, |id| ScalarValue::bigint(id.into())))

            }
            (PartitionKey, [id]) =>{let id=id.as_i64().ok().flatten().ok_or_else(||sql_error::invalid_row())?;
Ok(self.access.resolver()?.partition_key(Oid(id as u32))?.map_or(ScalarValue::NULL, text))
            }
            (PartitionConstraint, [id]) =>{let id=id.as_i64().ok().flatten().ok_or_else(||sql_error::invalid_row())?;
Ok(self.access.resolver()?.partition_constraint(Oid(id as u32))?.map_or(ScalarValue::NULL, text))
            }
            (RelationIsUpdatable, [id, triggers]) => {
                let mask = self.access.resolver()?.relation_is_updatable(
                    oid_arg(id)?, triggers.as_i64() == Ok(Some(1)),
                )?;
                Ok(ScalarValue::bigint(mask.into()))
            }
            (ColumnIsUpdatable, [id, number, triggers]) => {
                let number = number.as_i64().ok().flatten().ok_or_else(sql_error::invalid_row)?;
                let granted = self.access.resolver()?.column_is_updatable(
                    oid_arg(id)?, number.try_into()?, triggers.as_i64() == Ok(Some(1)),
                )?;
                Ok(ScalarValue::boolean(granted))
            }
            (HashPartition { variadic }, [id, modulus, remainder, keys @ ..]) => {
                self.hash_partition(id, modulus, remainder, keys, variadic)
            }
            (PartitionRoot, [id]) =>{let id=id.as_i64().ok().flatten().ok_or_else(||sql_error::invalid_row())?;
Ok(self.access.resolver()?.ancestors(Oid(id as u32))?.last()
                    .map_or(ScalarValue::NULL, |oid| ScalarValue::bigint((*oid).into())))
            }
            (StatisticsDefinition, [id]) => Ok(self.access.resolver()?.statistics_definition(oid_arg(id)?)?
                .map_or(ScalarValue::NULL, text)),
            (StatisticsExpressions, [id]) => Ok(self.access.resolver()?.statistics_expressions(oid_arg(id)?)?
                .map_or(ScalarValue::NULL, |values| physical_expr::text_array(values.into_iter().map(Some).collect()))),
            (StatisticsColumns, [id]) => Ok(self.access.resolver()?.statistics_columns(oid_arg(id)?)?
                .map_or(ScalarValue::NULL, text)),
            (Publishable, [id]) =>{let id=id.as_i64().ok().flatten().ok_or_else(||sql_error::invalid_row())?;
Ok(self.access.resolver()?.publishable(Oid(id as u32))?
                    .map_or(ScalarValue::NULL, |v| ScalarValue::bigint(v.into())))
            }
            (Version, []) => Ok(text("PostgreSQL 19.0 (seekdb)")),
            (Database, []) => Ok(text(self.session.instance.connection.as_ref()
                .ok_or_else(sql_error::invalid_row)?.name())),
            (SystemUser, []) => Ok(ScalarValue::NULL),
            (CurrentDate, []) | (CurrentTime(_), [] | [_]) => {
                let offset = self.current_time_offset().map_err(physical_expr::Error::from)?;
                let local = self.session.transaction_timestamp + i64::from(offset) * 1_000_000;
                const DAY: i64 = 86_400_000_000;
                let CurrentTime(with_zone) = function else {
                    return Ok(ScalarValue::bigint(local.div_euclid(DAY)));
                };
                let precision = match arguments {
                    [value] => value.as_i64().ok().flatten().filter(|p| (0..=6).contains(p))
                        .ok_or_else(sql_error::unsupported)? as u32,
                    _ => 6,
                };
                let step = 10_i64.pow(6 - precision);
                let micros = (local.rem_euclid(DAY) + step / 2) / step * step;
                let result = sql_types::postgres::time::Time { micros, east: with_zone.then_some(offset) }.to_string();
                Ok(text(result))
            }
            (User, []) => Ok(text(self.session.execution_settings().current_user())),
            (SessionUser, []) => Ok(text(self.session.settings.session_user())),
            (UserById, [oid]) =>{let oid=oid.as_i64().ok().flatten().ok_or_else(||sql_error::invalid_row())?;
Ok(text(self.access.resolver()?.user_name(Oid(oid as u32))?))
            }
            (CurrentSchemas, [implicit]) =>{let implicit=implicit.as_i64().ok().flatten().ok_or_else(||sql_error::invalid_row())?;

                let pending = self.pending().borrow();
                let settings = pending.as_deref().unwrap_or_else(|| self.session.execution_settings());
                let names = self.access.resolver()?.with_search_path(self.session.path_for(settings))
                    .current_schemas(implicit != 0)?;
                Ok(physical_expr::text_array(names.into_iter().map(Some).collect()))

            }
            (ViewPredicate(oid), args) => {
                let cached = self.view_filters.borrow().get(&oid).cloned();
                let plan = if let Some(plan) = cached { plan } else {
                    let resolver = self.access.resolver()?;
                    let plan = Arc::new(crate::select::plan_stored(
                        resolver, self.access, oid, resolver.view_predicate(oid)?,
                    )?);
                    let entry = ViewFilter::Cached(plan);
                    self.view_filters.borrow_mut().insert(oid, entry.clone());
                    entry
                };
                let probe = self.session.cancellation_probe();
                let control = self.session.read_control(&probe, &self.session.instance.active_workers);
                let (read, control) = match &plan {
                    ViewFilter::Cached(plan) => (plan.as_ref(), control),
                    ViewFilter::Observed(filters, index) => {
                        let (read, metrics) = filters.selected(*index)?;
                        (read, control.with_metrics(metrics))
                    }
                };
                let mut found = false;
                self.evaluate(|eval| read.execute(args, self.access, control, eval, |mut batches| {
                    found = batches.next(std::num::NonZeroUsize::MIN, &mut column_batch::DataChunk::default())?;
                    Ok(())
                }))?;
                Ok(ScalarValue::boolean(found))
            }
            (UserComparison { procedure: oid, .. }, args @ [_, _]) => {
                // The control expression already evaluated both operands. Compile
                // the call on those two slots once per statement and snapshot.
                let cached = self.comparisons.borrow().get(&oid).cloned();
                let program = if let Some(program) = cached { program } else {
                    let def = self.access.resolver()?.comparison_function(oid)?;
                    let operands = def.args.iter().enumerate().map(|(i, ty)| {
                        query::Expr::Column(query::ColumnRef::Column(query::Var {
                            relation: query::RelationIndex(0),
                            identity: query::ColumnIdentity::Catalog(query::CatalogColumnId(i as u64 + 1)),
                            column_type: sql_types::ColumnDesc { sql_type: ty.clone(), nullable: true },
                            width: catalog_types::ColumnWidth::Default,
                            generated: false,
                        }))
                    }).collect();
                    let call = query::Expr::Call {
                        function: query::Function::Sql { oid, supplied: 2, operator: None }, operands,
                        return_type: def.result.clone(), nullable: true, sql: Some(def),
                    };
                    let program = plan_builder::build_session_expression(&call, &[1, 2]).map_err(|_| sql_error::unsupported())?;
                    self.comparisons.borrow_mut().insert(oid, program.clone());
                    program
                };
                self.evaluate(|ctx| {
                    let functions = FunctionContext { control, batch_row, ..ctx.functions };
                    let evaluation = physical_expr::ColumnEvaluation::values(args, &[], EvalContext { functions, ..ctx });
                    Ok(evaluation.value(&program)?)
                })
            }
            (Stored(call), args) => self.invoke_routine(call, args),
            (ToJsonb(Some(ty)), [value]) => {
                Ok(physical_expr::postgres_input(self.to_json(value, ty)?, Oid::JSONB, -1)?)
            }
            (ToJson(Some(ty)), [value, pretty]) => {
                let raw = self.to_json(value, ty)?;
                Ok(text(if pretty.as_i64() == Ok(Some(1)) { json::line_feeds(raw) } else { raw }))
            }
            (ToJson(Some(ty)), [value]) => self.to_json(value, ty).map(text),
            (JsonArray { absent, binary }, args) => {
                if absent && args.iter().any(ScalarValue::is_null) {
                    let kept = args.iter().filter(|v| !v.is_null()).cloned().collect::<Vec<_>>();
                    json::build(&kept, false, binary)
                } else {
                    json::build(args, false, binary)
                }
            }
            (JsonPopulate { mode, target, .. }, args) => TypeInput { calls: self, control, batch_row }.populate_scalar(target, mode, args, None),
            (JsonRecord, args) => json::record(args).map(text),
            (JsonKey(ty), [value]) => self.json_key(value, ty).map(text),
            (JsonBuild { object, binary }, args) => json::build(args, object, binary),
            (Strpos, [input, needle]) => {
                let input = text_arg(input)?;
                let index = input.find(text_arg(needle)?).map_or(0, |pos| input[..pos].chars().count() + 1);
                Ok(ScalarValue::bigint(index as i64))
            }
            (op @ (ArrayPosition(ty) | ArrayPositions(ty)), [array, value, rest @ ..]) => {
                if array.is_null() {
                    return Ok(ScalarValue::NULL);
                }
                let array = sql_types::postgres::Array::parse(text_arg(array)?, ty)
                    .ok_or_else(sql_error::invalid_row)?;
                if array.dimensions.len() > 1 {
                    return Err(Diagnostic::error(SqlState::FEATURE_NOT_SUPPORTED,
                        "searching for elements in multidimensional arrays is not supported").into());
                }
                let lower = i64::from(array.lower());
                let start = match rest.first() {
                    None => lower,
                    Some(arg) => arg.as_i64().map_err(physical_expr::Error::from)?.ok_or_else(|| {
                        Diagnostic::error(SqlState::NULL_VALUE_NOT_ALLOWED, "initial position must not be null")
                    })?,
                };
                let element = ty.array_element().ok_or_else(sql_error::invalid_row)?;
                // Search with the array storage codec, including t/f and object OIDs.
                let needle = (!value.is_null()).then(|| physical_expr::array_item_text(value, element)).transpose()?;
                let key = |item| sql_types::postgres::Array::element_key(element, item);
                let needle = needle.as_deref().map(key);
                let skip = (start - lower).max(0) as usize;
                // Canonical array elements preserve NULL separately from the string "NULL".
                let mut positions = array.elements.iter().enumerate().skip(skip)
                    .filter(|(_, item)| item.as_deref().map(key) == needle).map(|(i, _)| lower + i as i64);
                if matches!(op, ArrayPositions(_)) {
                    Ok(physical_expr::text_array(positions.map(|i| Some(i.to_string())).collect()))
                } else {
                    Ok(positions.next().map_or(ScalarValue::NULL, ScalarValue::bigint))
                }
            }
            (Ascii, [input]) => {
                let raw = input.as_bytes().map_err(physical_expr::Error::from)?.ok_or_else(sql_error::invalid_row)?;
                let code = match std::str::from_utf8(raw) {
                    Ok(text) => text.chars().next(),
                    Err(error) if error.valid_up_to() > 0 => std::str::from_utf8(&raw[..error.valid_up_to()])?.chars().next(),
                    Err(_) => return Err(Diagnostic::error(
                        SqlState::CHARACTER_NOT_IN_REPERTOIRE,
                        r#"invalid byte sequence for encoding "UTF8""#,
                    ).into()),
                }.map_or(0, |ch| ch as i64);
                Ok(ScalarValue::bigint(code))
            }
            (ParseIdent, [input, strict]) => {
                let input = text_arg(input)?;
                let strict = strict.as_i64().map_err(physical_expr::Error::from)?.ok_or_else(sql_error::invalid_row)? != 0;
                let names = sql_types::postgres::identifier::parse_qualified(input, strict).map_err(|detail| {
                    let mut error = Diagnostic::error(SqlState::INVALID_PARAMETER_VALUE,
                        format!(r#"string is not a valid identifier: "{input}""#));
                    error.detail = detail.map(str::to_owned);
                    error
                })?;
                Ok(physical_expr::text_array(names.into_iter().map(Some).collect()))
            }
            (StringToArray, [input, delimiter, rest @ ..]) => {
                if input.is_null() { return Ok(ScalarValue::NULL); }
                Ok(physical_expr::text_array(split_text(input, delimiter, rest, None)?.collect()))
            }
            (SplitPart, [input, delimiter, field]) => {
                let input = text_arg(input)?;
                let delimiter = text_arg(delimiter)?;
                let field = field.as_i64().map_err(physical_expr::Error::from)?.ok_or_else(sql_error::invalid_row)?;
                if field == 0 {
                    return Err(Diagnostic::error(SqlState::INVALID_PARAMETER_VALUE,
                        "field position must not be zero").into());
                }
                if delimiter.is_empty() {
                    return Ok(text(if field.abs() == 1 { input } else { "" }));
                }
                // Count from the left even for a negative field. Reversing
                // the search changes which overlapping delimiters match.
                let mut parts = input.split(delimiter);
                let index = if field < 0 { parts.clone().count() as i64 + field } else { field - 1 };
                Ok(text(usize::try_from(index).ok().and_then(|i| parts.nth(i)).unwrap_or("")))
            }
            (StartsWith, [input, prefix]) =>{let input=input.as_bytes().ok().flatten().ok_or_else(||sql_error::invalid_row())?;let prefix=prefix.as_bytes().ok().flatten().ok_or_else(||sql_error::invalid_row())?;
Ok(ScalarValue::bigint(i64::from(input.starts_with(prefix))))
            }
            (Replace, [input, from, to]) =>{let input=input.as_bytes().ok().flatten().ok_or_else(||sql_error::invalid_row())?;let from=from.as_bytes().ok().flatten().ok_or_else(||sql_error::invalid_row())?;let to=to.as_bytes().ok().flatten().ok_or_else(||sql_error::invalid_row())?;

                let decode = |v| std::str::from_utf8(v).map_err(|_| sql_error::invalid_row());
                let (input, from, to) = (decode(input)?, decode(from)?, decode(to)?);
                Ok(text(if from.is_empty() { input.to_owned() } else { input.replace(from, to) }))

            }
            (FunctionDefinition, [id]) => Ok(self.access.resolver()?
                .function_sql(oid_arg(id)?)?.map_or(ScalarValue::NULL, text)),
            (Repeat, [value, count]) => {
                let input = text_arg(value)?;
                let count = count.as_i64().map_err(physical_expr::Error::from)?.ok_or_else(sql_error::invalid_row)?;
                let count = count.max(0) as usize;
                // A varlena datum includes a four-byte header in its size limit.
                if input.len().checked_mul(count).is_none_or(|size| size > (1 << 30) - 1 - 4) {
                    return Err(Diagnostic::error(SqlState::PROGRAM_LIMIT_EXCEEDED, "requested length too large").into());
                }
                Ok(text(input.repeat(count)))
            }
            (Lpad | Rpad, [value, count, rest @ ..]) => {
                let width = count.as_i64().map_err(physical_expr::Error::from)?.ok_or_else(sql_error::invalid_row)?;
                let fill = rest.first().map(text_arg).transpose()?.unwrap_or(" ");
                pad_text(text_arg(value)?, width.max(0) as usize, fill, function == Lpad)
            }
            (op @ (JsonbSet | JsonbInsert | JsonbSetLax | JsonbDeletePath), args) => json::edit_path(op, args),
            (JsonbDeleteIndex, [document, index]) => {
                let index = index.as_i64().map_err(physical_expr::Error::from)?.ok_or_else(sql_error::invalid_row)?;
                ::json::postgres::delete_index(text_arg(document)?, index as i32)
                    .map(text).map_err(|e| json::mutation_error(e, "cannot delete from scalar"))
            }
            (JsonbDeleteKey, [document, key]) => {
                ::json::postgres::delete_key(text_arg(document)?, text_arg(key)?)
                    .map(text).map_err(|e| json::mutation_error(e, "cannot delete from scalar"))
            }
            (MakeInterval, [parts @ .., seconds]) if parts.len() == 6 => {
                let mut units = [0; 6];
                for (unit, value) in units.iter_mut().zip(parts) {
                    let n = value.as_i64().map_err(physical_expr::Error::from)?.ok_or_else(sql_error::invalid_row)?;
                    *unit = i32::try_from(n).map_err(|_| sql_error::invalid_row())?;
                }
                let seconds = seconds.as_float().map_err(physical_expr::Error::from)?.ok_or_else(sql_error::invalid_row)?;
                if seconds.is_finite() && (seconds * 1_000_000.0).is_infinite() {
                    return Err(Diagnostic::error(SqlState::NUMERIC_VALUE_OUT_OF_RANGE, "value out of range: overflow").into());
                }
                sql_function::make_interval(units, seconds).ok_or_else(|| {
                    Diagnostic::error(SqlState::DATETIME_FIELD_OVERFLOW, "interval out of range").into()
                })
            }
            (RegexpMatch, [input, pattern, flags @ ..]) => {
                let flags = flags.first().map(text_arg).transpose()?.unwrap_or_default();
                let groups = sql_function::regexp_matches(text_arg(input)?, text_arg(pattern)?, flags, false)?;
                Ok(groups.into_iter().next().map_or(ScalarValue::NULL, physical_expr::text_array))
            }
            (RegexpReplace, [input, pattern, replacement, flags @ ..]) => {
                let flags = flags.first().map(text_arg).transpose()?.unwrap_or_default();
                sql_function::regexp_replace(text_arg(input)?, text_arg(pattern)?, text_arg(replacement)?, flags)
                    .map(text).map_err(Into::into)
            }
            (QuoteNullable | QuoteNullableAny, [value]) if value.is_null() => Ok(text("NULL")),
            (QuoteLiteral | QuoteLiteralAny | QuoteNullable | QuoteNullableAny, [value]) =>
                Ok(text(quote_value(text_arg(value)?))),
            (TypeOutput(ty), [value]) => physical_expr::type_output(value, ty).map(text).map_err(Into::into),
            (ConcatWs | Format, [first, ..]) if first.is_null() => Ok(ScalarValue::NULL),
            (ConcatWs, [separator, values @ ..]) => {
                let parts = values.iter().filter(|v| !v.is_null()).map(text_arg)
                    .collect::<error::Result<Vec<_>>>()?;
                Ok(text(parts.join(text_arg(separator)?)))
            }
            (Format, [pattern, values @ ..]) => format_values(pattern, values),
            (CatalogVisible(class), [id]) => {
                let visible = self.access.resolver()?.catalog_visible(class, oid_arg(id)?)?;
                Ok(visible.map_or(ScalarValue::NULL, |v| ScalarValue::bigint(v.into())))
            }
            (SharedDescription, [id, class]) => Ok(self.access.resolver()?
                .shared_description(oid_arg(id)?, text_arg(class)?)?.map_or(ScalarValue::NULL, text)),
            (TablespaceLocation, [id]) => Ok(self.access.resolver()?
                .tablespace_location(oid_arg(id)?)?.map_or(ScalarValue::NULL, text)),
            (TablespaceSize, [id]) => Ok(self.access.resolver()?
                .tablespace_size(oid_arg(id)?)?.map_or(ScalarValue::NULL, |v| ScalarValue::bigint(v as i64))),
            (TablespaceSizeByName, [name]) => Ok(self.access.resolver()?
                .tablespace_size_by_name(text_arg(name)?)?.map_or(ScalarValue::NULL, |v| ScalarValue::bigint(v as i64))),
            (DatabaseSizeByOid, [id]) => Ok(self.access.resolver()?
                .database_size_by_oid(oid_arg(id)?)?.map_or(ScalarValue::NULL, |v| ScalarValue::bigint(v as i64))),
            (DatabaseSize, [name]) =>
                Ok(ScalarValue::bigint(self.access.resolver()?.database_size(text_arg(name)?)? as i64)),
            (HasRole, [actors @ .., role, privilege]) => {
                let resolver = self.access.resolver()?;
                let resolve = |value: &ScalarValue| -> error::Result<Oid> {
                    if value.as_i64().is_ok() {
                        oid_arg(value)
                    } else {
                        Ok(resolver.role_id(text_arg(value)?)?)
                    }
                };
                let actor = match actors {
                    [] => Oid(self.session.execution_settings().current_role()),
                    [user] => resolve(user)?,
                    _ => return Err(sql_error::invalid_row()),
                };
                let granted = resolver.has_role_id(actor, resolve(role)?, text_arg(privilege)?)?;
                Ok(ScalarValue::bigint(granted.into()))
            }
            (ReadBinaryFile, [path]) => {
                if !self.session.execution_settings().superuser() {
                    return Err(Diagnostic::error(SqlState::INSUFFICIENT_PRIVILEGE,
                        "permission denied for function pg_read_binary_file").into());
                }
                let bytes = crate::copy_files::read_binary(text_arg(path)?)?;
                Ok(ScalarValue::binary(bytes.into()))
            }
            (DatabaseEncoding, []) => Ok(text("UTF8")),
            (EncodingId, [name]) => Ok(ScalarValue::bigint(
                Encoding::parse(text_arg(name)?).map_or(-1, |encoding| encoding as i64),
            )),
            (EncodingName, [code]) => {
                let id = code.as_i64().map_err(physical_expr::Error::from)?.ok_or_else(sql_error::invalid_row)?;
                Ok(text(Encoding::name_of(id)))
            }
            (SizePretty, [bytes]) => {
                let bytes = bytes.as_i64().ok().flatten().or_else(|| {
                    bytes.as_decimal().ok().flatten()?.truncated_coefficient_i64(0)
                }).ok_or_else(sql_error::invalid_row)?;
                Ok(text(size_pretty(bytes)))
            }
            (RelationFilenode, [id]) =>{let id=id.as_i64().ok().flatten().ok_or_else(||sql_error::invalid_row())?;
Ok(self.access.resolver()?
                .relation_filenode(Oid(id as u32))?
                .map_or(ScalarValue::NULL, |node| ScalarValue::bigint(node.into())))
            }
            (FilenodeRelation, [space, node]) =>{let space=space.as_i64().ok().flatten().ok_or_else(||sql_error::invalid_row())?;let node=node.as_i64().ok().flatten().ok_or_else(||sql_error::invalid_row())?;
Ok(self.access.resolver()?
                .filenode_relation(Oid(space as u32), Oid(node as u32))?
                .map_or(ScalarValue::NULL, |relation| ScalarValue::bigint(relation.into())))
            }
            (RelationSize, [id, rest @ ..]) => {
                let resolver = self.access.resolver()?;
                let oid = oid_arg(id)?;
                let fork = rest.first().map(text_arg).transpose()?.unwrap_or("main");
                let bytes = if fork == "main" {
                    resolver.table_size(oid)?
                } else if resolver.table_size(oid)?.is_none() {
                    None
                } else if matches!(fork, "vm" | "fsm" | "init") {
                    // The tablet has no separately allocated free-space,
                    // visibility map or unlogged initialization fork.
                    Some(0)
                } else {
                    let mut error = Diagnostic::error(SqlState::INVALID_PARAMETER_VALUE, "invalid fork name");
                    error.hint = Some(r#"Valid fork names are "main", "fsm", "vm", and "init"."#.into());
                    return Err(error.into());
                };
                Ok(bytes.map_or(ScalarValue::NULL, |n| ScalarValue::bigint(n as i64)))
            }
            (TableSize, [id]) =>{let id=id.as_i64().ok().flatten().ok_or_else(||sql_error::invalid_row())?;
Ok(self.access.resolver()?.table_size(Oid(id as u32))?
                .map_or(ScalarValue::NULL, |bytes| ScalarValue::bigint(bytes as i64)))
            }
            (RuleDefinition, [id, rest @ ..]) =>{let id=id.as_i64().ok().flatten().ok_or_else(||sql_error::invalid_row())?;

                let pretty = rest.len()==1 && rest[0].as_i64()==Ok(Some(1));
                Ok(self.access.resolver()?.rule_sql(Oid(id as u32), pretty)?.map_or(ScalarValue::NULL, text))

            }
            (ObjectDescription, [id, rest @ ..]) =>{let id=id.as_i64().ok().flatten().ok_or_else(||sql_error::invalid_row())?;

                let class = match rest {
                    [name] => Some(std::str::from_utf8(name.as_bytes().ok().flatten().ok_or_else(sql_error::invalid_row)?).map_err(|_| sql_error::invalid_row())?),
                    _ => None,
                };
                Ok(self.access.resolver()?.description(Oid(id as u32), class, 0)?.map_or(ScalarValue::NULL, text))

            }
            (ColumnDescription, [id, n]) =>{let id=id.as_i64().ok().flatten().ok_or_else(||sql_error::invalid_row())?;let n=n.as_i64().ok().flatten().ok_or_else(||sql_error::invalid_row())?;
Ok(self.access.resolver()?.description(Oid(id as u32), Some("pg_class"), n)?.map_or(ScalarValue::NULL, text))
            }
            (FunctionSqlBody, [id]) => {
                let body = self.access.resolver()?.function_sql_body(oid_arg(id)?)?;
                Ok(body.map_or(ScalarValue::NULL, text))
            }
            (FunctionArguments | FunctionIdentityArguments, [id]) => {
                let oid = Oid(id.as_i64().ok().flatten().ok_or_else(sql_error::invalid_row)? as u32);
                let resolver = self.access.resolver()?;
                let args = if matches!(function, FunctionIdentityArguments) {
                    resolver.function_identity_arguments(oid)?
                } else {
                    resolver.function_arguments(oid)?
                };
                Ok(args.map_or(ScalarValue::NULL, text))
            }
            (FunctionResult, [id]) =>{let id=id.as_i64().ok().flatten().ok_or_else(||sql_error::invalid_row())?;
Ok(self.access.resolver()?.function_result(Oid(id as u32))?.map_or(ScalarValue::NULL, text))
            }
            (TableVisible | FunctionVisible | TypeVisible, [oid]) =>{let oid=oid.as_i64().ok().flatten().ok_or_else(||sql_error::invalid_row())?;

                let pending = self.pending().borrow();
                let resolver = self.access.runtime_resolver(pending.as_deref())?;
                let oid = Oid(oid as u32);
                let visible = match function {
                    TableVisible => resolver.table_visible(oid)?,
                    FunctionVisible => resolver.function_visible(oid)?,
                    _ => resolver.type_visible(oid)?,
                };
                Ok(visible.map_or(ScalarValue::NULL, |v| ScalarValue::bigint(v.into())))

            }
            (IndexDef, [oid, rest @ ..]) =>{let oid=oid.as_i64().ok().flatten().ok_or_else(||sql_error::invalid_row())?;

                let column=rest.first().and_then(|v|v.as_i64().ok().flatten()).unwrap_or_default();
                Ok(self.access.resolver()?.index_definition(Oid(oid as u32), column, rest.get(1).is_some_and(|v|v.as_i64()==Ok(Some(1))))?
                    .map_or(ScalarValue::NULL, text))

            }
            (TriggerDef, [oid, rest @ ..]) =>{let oid=oid.as_i64().ok().flatten().ok_or_else(||sql_error::invalid_row())?;
Ok(self.access.resolver()?.trigger_definition(
                    Oid(oid as u32), rest.first().is_some_and(|v|v.as_i64()==Ok(Some(1))),
                )?.map_or(ScalarValue::NULL, text))
            }
            (DescribeObject, [class, object, sub]) => {
                let sub = sub.as_i64().ok().flatten().ok_or_else(sql_error::invalid_row)?;
                Ok(self.access.resolver()?.describe_object(oid_arg(class)?, oid_arg(object)?, sub)?
                    .map_or(ScalarValue::NULL, text))
            }
            (ConstraintDef, [oid, rest @ ..]) =>{let oid=oid.as_i64().ok().flatten().ok_or_else(||sql_error::invalid_row())?;
Ok(self.access.resolver()?.constraint_definition(
                    Oid(oid as u32), rest.first().is_some_and(|v|v.as_i64()==Ok(Some(1))),
                )?
                    .map_or(ScalarValue::NULL, text))
            }
            (ExpressionDef, [node, rel, rest @ ..]) =>{let node=node.as_bytes().ok().flatten().ok_or_else(||sql_error::invalid_row())?;let rel=rel.as_i64().ok().flatten().ok_or_else(||sql_error::invalid_row())?;

                let node = std::str::from_utf8(node).map_err(|_| sql_error::invalid_row())?;
                let pretty = rest.first().is_some_and(|v| v.as_i64() == Ok(Some(1)));
                Ok(self.access.resolver()?.expression_definition(node, Oid(rel as u32), pretty)?
                    .map_or(ScalarValue::NULL, text))

            }
            (BaseType, [value]) => {
                let id = value.as_i64().map_err(physical_expr::Error::from)?.ok_or_else(sql_error::invalid_row)?;
                let resolver = self.access.resolver()?;
                let mut oid = Oid(id as u32);
                let mut seen = std::collections::BTreeSet::new();
                loop {
                    let Some(row) = resolver.type_definition(oid)? else { return Ok(ScalarValue::NULL) };
                    if row.typtype != "d" {
                        return Ok(ScalarValue::bigint(i64::from(oid)));
                    }
                    if !seen.insert(oid) { return Err(catalog::Error::InvalidCatalog.into()); }
                    oid = row.typbasetype;
                }
            }
            (FormatType,[v,_]) if v.is_null()=> Ok(ScalarValue::NULL),
            (FormatType, [oid, m]) =>{let oid=oid.as_i64().ok().flatten().ok_or_else(||sql_error::invalid_row())?;

                let typmod=m.as_i64().map_err(physical_expr::Error::from)?.map(|m|m as i32);
                Ok(text(self.access.resolver()?.format_type(Oid(oid as u32), typmod)?))

            }
            (MyTempSchema, []) => {
                let oid = match self.session.temporary.get() {
                    Some(ns) => self.access.resolver()?.namespace_oid(ns.name())?,
                    None => None,
                };
                Ok(ScalarValue::bigint(oid.map_or(0, Into::into)))
            }
            (CurrentSchema, []) => {
                // A nested routine can change the shared attempt's search path
                // without going through this evaluator's set_config call.
                let pending = self.pending().borrow();
                if pending.is_none() {
                    if let Some(schema) = self.schema.borrow().as_ref() {
                        return Ok(schema.clone());
                    }
                }
                let settings = pending.as_deref().unwrap_or_else(|| self.session.execution_settings());
                let path = self.session.path_for(settings);
                let resolver = self.access.resolver()?.with_search_path(path);
                // pg_temp as the first usable entry is a request to create the
                // namespace lazily. A previous creation may have rolled back.
                let mut schema = resolver.current_schema()?;
                if let Some(index) = settings.search_path().iter().position(|s| s == "pg_temp") {
                    let prior = catalog::SearchPath::new(&settings.search_path()[..index], settings.current_user());
                    if resolver.with_search_path(prior).current_schema()?.is_none() {
                        let namespace = self.session.temporary.get_or_init(Default::default);
                        if resolver.namespace_oid(namespace.name())?.is_none() {
                            let tx = self.access.owner.ok_or_else(sql_error::unsupported)?;
                            self.session.ddl_context(tx)?.ensure_temporary_namespace(namespace)?;
                            namespace.record_access();
                        }
                        schema = Some(namespace.name());
                    }
                }
                let schema = schema.map_or(ScalarValue::NULL, system_view::text);
                if pending.is_none() {
                    self.schema.replace(Some(schema.clone()));
                }
                Ok(schema)
            }
            (ArrayDomainInput(oid, modifier), [value]) => {
                let bytes = value.as_bytes().map_err(physical_expr::Error::from)?.ok_or_else(sql_error::invalid_row)?;
                Ok(physical_expr::postgres_input(std::str::from_utf8(bytes)?.into(), oid, modifier)?)
            }
            (RangeConstructor(oid), args) => {
                let subtype =
                    self.access.resolver()?.range_subtype(oid)?.ok_or_else(sql_error::invalid_row)?;
                range::construct(oid, subtype, args)
            }
            (RangeBound { upper, subtype }, [value]) => range::bound(text_arg(value)?, upper, subtype),
            (DomainInput(oid, position), [value]) => {
                let mut cache = self.domain_checks.borrow_mut();
                let checks = match cache.entry(oid) {
                    std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
                    std::collections::btree_map::Entry::Vacant(entry) => {
                        entry.insert(self.access.resolver()?.domain_input_checks(oid)?.into())
                    }
                };
                // A function invoked by a CHECK can itself coerce another domain.
                let checks = std::sync::Arc::clone(checks);
                drop(cache);
                for check in checks.iter() {
                    let context = self.context();
                    let functions = FunctionContext { control, batch_row, ..context.functions };
                    let checks = crate::CheckContext(EvalContext { functions, ..context });
                    if let Err(error) = check.verify_in("", arguments, None, &checks) {
                        // SQL return domains and soft input checks may consume the
                        // error here, before the outer execution boundary.
                        let error = self.execution_error(error);
                        if let Some(offset) = position {
                            if matches!(error.downcast_ref::<catalog::Error>(),
                                Some(catalog::Error::DomainNull { .. } | catalog::Error::DomainCheckViolation { .. }))
                            {
                                return Err(crate::diagnostic::into_diagnostic(error)?.at_offset(offset).into());
                            }
                        }
                        return Err(error);
                    }
                }
                Ok(value.clone())
            }
            (RecordInput(oid), [value]) => {
                if value.is_null() {
                    return Ok(ScalarValue::NULL);
                }
                let mut cache = self.record_fields.borrow_mut();
                let fields = match cache.entry(oid) {
                    std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
                    std::collections::btree_map::Entry::Vacant(entry) => {
                        let fields = self.access.resolver()?.composite_fields(oid)?;
                        entry.insert(fields.into_iter().map(|(_, ty)| ty).collect())
                    }
                };
                let fields = std::sync::Arc::clone(fields);
                drop(cache);
                physical_expr::record::normalize(value, &fields, |oid, field| {
                    self.invoke_at(DomainInput(oid, None), std::slice::from_ref(field), control, batch_row).map(|_| ())
                })
            }
            (EnumRange(oid), [_] | [_, _]) => {
                let resolver = self.access.resolver()?;
                let ty = resolver.resolve_type(oid, -1, Oid::INVALID)?;
                let members = ty.enum_members().ok_or_else(sql_error::invalid_row)?;
                let mut start = 0;
                let mut end = members.entries().len();
                if let [a, b] = arguments {
                    let rank = |v: &ScalarValue| v.enum_member().and_then(|m| members.rank(m))
                        .ok_or_else(sql_error::invalid_row);
                    if !a.is_null() { start = rank(a)?; }
                    if !b.is_null() { end = rank(b)? + 1; }
                }
                let mut items = Vec::with_capacity(end.saturating_sub(start));
                for (_, label) in &members.entries()[start.min(end)..end] {
                    let member = binding::catalog::enum_input(resolver, &ty, label)?;
                    items.push(Some(member.0.to_string()));
                }
                Ok(text(sql_types::postgres::Array::vector(1, items).to_string()))
            }
            (EnumEndpoint { ty: oid, last }, [_]) => {
                let resolver = self.access.resolver()?;
                let ty = resolver.resolve_type(oid, -1, Oid::INVALID)?;
                let members = ty.enum_members().ok_or_else(sql_error::invalid_row)?.entries();
                let endpoint = if last { members.last() } else { members.first() };
                let Some((_, label)) = endpoint else {
                    let name = resolver.format_type(oid, None)?;
                    return Err(Diagnostic::error(SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                        format!("enum {name} contains no values")).into());
                };
                let member = binding::catalog::enum_input(resolver, &ty, label)?;
                Ok(ScalarValue::named_enum(&ty, member).map_err(physical_expr::Error::from)?)
            }
            (EnumInput(oid), [raw]) => {
                let resolver = self.access.resolver()?;
                let ty = resolver.resolve_type(oid, -1, Oid::INVALID)?;
                let member = binding::catalog::enum_input(resolver, &ty, text_arg(raw)?)?;
                Ok(ScalarValue::named_enum(&ty, member).map_err(physical_expr::Error::from)?)
            }
            // The listener starts after recovery. There is no hot standby mode.
            (IsInRecovery, []) => Ok(ScalarValue::boolean(false)),
            (CurrentWalLsn, []) => {
                let lsn = self.access.instance.engine().current_wal_lsn()?;
                Ok(ScalarValue::bigint(sql_types::postgres::Lsn(lsn).packed()))
            }
            (AclDefault | MakeAclItem | AclContains | TablePrivilege | ColumnPrivilege | AnyColumnPrivilege | SequencePrivilege | FunctionPrivilege
                | TypePrivilege | SchemaPrivilege | DatabasePrivilege | LanguagePrivilege | LargeObjectPrivilege | ObjectAcl, args) =>
                self.privilege_function(function, args),
            (LoCreate | LoUnlink | LoOpen | LoClose | LoRead | LoWrite | LoTruncate
                | LoGet | LoPut | LoImport | LoExport, args) => self.large_object_function(function, args),
            (TerminateBackend, [pid, rest @ ..]) => {
                let pid = pid.as_i64().ok().flatten().ok_or_else(sql_error::invalid_row)? as i32;
                if rest.first().and_then(|v| v.as_i64().ok().flatten()).is_some_and(|n| n < 0) {
                    return Err(Diagnostic::error(SqlState::NUMERIC_VALUE_OUT_OF_RANGE,
                        "\"timeout\" must not be negative").into());
                }
                let Some(owner) = self.access.instance.backends.owner(pid) else {
                    return Ok(ScalarValue::boolean(false));
                };
                self.access.resolver()?.check_terminate_backend(owner)?;
                // Sessions share a process. Never deliver an OS signal using a session ID.
                Err(sql_error::unsupported())
            }
            (InputIsValid, [value, name]) => Ok(ScalarValue::boolean(TypeInput { calls: self, control, batch_row }.input_error(value, name)?.is_none())),
            (InputErrorInfo | SequenceData | SequenceParameters, args) => {
                let types = function.output_fields().iter().map(|(_, ty)| ty.sql_type()).collect::<Vec<_>>();
                Ok(physical_expr::record::construct(self.output_row(function, args, TypeInput { calls: self, control, batch_row })?, &types)?)
            }
            (SequenceLastValue | SetValue | CurrentValue | LastValue, args) =>
                self.sequence_function(function, args),
            (ExportSnapshot, []) => {
                let tx = self.access.owner.ok_or(physical_expr::Error::MissingInput)?;
                if self.session.settings.last_savepoint().is_some() {
                    return Err(Diagnostic::error(SqlState::ACTIVE_SQL_TRANSACTION,
                        "cannot export a snapshot from a subtransaction").into());
                }
                let store = self.access.instance;
                let ordinal = store.engine().export_snapshot(tx, &self.access.snapshot, store.catalog()?.database_oid().0)?;
                Ok(system_view::text(super::snapshot_name(tx.id(), ordinal)))
            }
            (CurrentSnapshot, []) => {
                let ids = self.access.snapshot.transaction_ids()?;
                let snapshot = sql_types::postgres::PgSnapshot {
                    xmin: ids.xmin, xmax: ids.xmax, xip: ids.in_progress,
                };
                Ok(system_view::text(snapshot.to_string()))
            }
            (SnapshotXmin(format) | SnapshotXmax(format), [value]) => {
                let snap = sql_types::postgres::PgSnapshot::parse(text_arg(value)?).ok_or(physical_expr::Error::InvalidText)?;
                let id = if matches!(function, SnapshotXmin(_)) { snap.xmin } else { snap.xmax };
                Ok(ScalarValue::bigint(format.encode(id)))
            }
            (VisibleInSnapshot(format), [xid, value]) => {
                let id = xid.as_i64().map_err(physical_expr::Error::from)?.ok_or_else(sql_error::invalid_row)?;
                let snap = sql_types::postgres::PgSnapshot::parse(text_arg(value)?).ok_or(physical_expr::Error::InvalidText)?;
                Ok(ScalarValue::boolean(snap.visible(format.decode(id))))
            }
            (AssignedXactId(format), []) => {
                let Some(tx) = self.access.owner else { return Ok(ScalarValue::NULL) };
                if tx.id_is_exposed() || self.access.snapshot.has_transaction_writes() {
                    Ok(ScalarValue::bigint(format.encode(tx.exposed_id())))
                } else {
                    Ok(ScalarValue::NULL)
                }
            }
            (XactStatus(format), [value]) => {
                use engine::TransactionStatus;
                let raw = value.as_i64().map_err(physical_expr::Error::from)?.ok_or_else(sql_error::invalid_row)?;
                let id = format.decode(raw);
                // InvalidTransactionId, BootstrapTransactionId and FrozenTransactionId
                // are independent of the epoch.
                let status = match id as u32 {
                    0 => TransactionStatus::Unknown,
                    1 | 2 => TransactionStatus::Committed,
                    _ => self.access.snapshot.transaction_status(id)?,
                };
                Ok(match status {
                    TransactionStatus::Unknown => ScalarValue::NULL,
                    TransactionStatus::InProgress => text("in progress"),
                    TransactionStatus::Committed => text("committed"),
                    TransactionStatus::Aborted => text("aborted"),
                    TransactionStatus::Future => return Err(Diagnostic::error(
                        SqlState::INVALID_PARAMETER_VALUE,
                        format!("transaction ID {id} is in the future"),
                    ).into()),
                })
            }
            (CurrentXactId(format), []) => {
                let tx = self.access.owner.ok_or(physical_expr::Error::MissingInput)?;
                Ok(ScalarValue::bigint(format.encode(tx.exposed_id())))
            }
            (AdvisoryUnlockAll, []) => {
                self.access.instance.engine().advisory_unlock_all(self.session.client_id);
                self.session.holds_advisory_locks.set(false);
                Ok(ScalarValue::binary(Default::default()))
            }
            (AdvisoryLock(shared) | TryAdvisoryLock(shared) | AdvisoryXactLock(shared)
            | TryAdvisoryXactLock(shared) | AdvisoryUnlock(shared), args) => {
                use engine::{AdvisoryKey, AdvisoryScope};
                let int = |v: &ScalarValue| v.as_i64().ok().flatten().ok_or_else(sql_error::invalid_row);
                let key = match args {
                    [id] => AdvisoryKey::Single(int(id)?),
                    [a, b] => AdvisoryKey::Pair(int(a)? as i32, int(b)? as i32),
                    _ => return Err(sql_error::invalid_parameters()),
                };
                let engine = self.access.instance.engine();
                let database = self.access.instance.catalog()?.database_oid().0;
                if matches!(function, AdvisoryUnlock(_)) {
                    let unlocked = engine.advisory_unlock(self.session.client_id, database, key, shared);
                    if !unlocked {
                        let mode = if shared { "ShareLock" } else { "ExclusiveLock" };
                        self.session.notices.borrow_mut().push(super::Notice::new(
                            "WARNING", SqlState::WARNING, format!("you don't own a lock of type {mode}"),
                        ));
                    }
                    return Ok(ScalarValue::bigint(unlocked.into()));
                }
                let tx = self.access.owner.ok_or(physical_expr::Error::MissingInput)?;
                let scope = if matches!(function, AdvisoryXactLock(_) | TryAdvisoryXactLock(_)) {
                    AdvisoryScope::Transaction
                } else {
                    AdvisoryScope::Session
                };
                let wait = matches!(function, AdvisoryLock(_) | AdvisoryXactLock(_));
                let granted = engine.advisory_lock(tx, database, key, scope, shared, wait)?;
                if granted && scope == AdvisoryScope::Session {
                    self.session.holds_advisory_locks.set(true);
                }
                if wait {
                    Ok(ScalarValue::binary(Default::default()))
                } else {
                    Ok(ScalarValue::bigint(granted.into()))
                }
            }
            (TimeOfDay, []) => {
                let pending = self.pending().borrow();
                let settings = pending.as_deref().unwrap_or(&self.session.settings);
                let Some(super::Setting::TimeZone(zone)) = settings.get(Key::TimeZone) else { unreachable!() };
                let now = chrono::DateTime::<chrono::Utc>::from(std::time::SystemTime::now());
                let (offset, abbreviation) = zone.wall_clock_zone(now.timestamp()).ok_or_else(sql_error::invalid_row)?;
                let local = now + chrono::Duration::seconds(i64::from(offset));
                Ok(text(format!("{} {}", local.format("%a %b %d %T%.6f %Y"), abbreviation)))
            }
            (TriggerDepth, []) => Ok(ScalarValue::integer(self.session.trigger_depth.get())),
            (BackendPid, []) => Ok(ScalarValue::bigint(self.session.client_id as i32 as i64)),
            (BlockingPids, [pid]) => {
                let pid = pid.as_i64().map_err(physical_expr::Error::from)?.ok_or_else(sql_error::invalid_row)?;
                let clients = self.access.instance.engine().blocking_clients(pid as u32);
                let array = sql_types::postgres::Array::vector(1,
                    clients.into_iter().map(|id| Some((id as i32).to_string())).collect());
                Ok(text(array.to_string()))
            }
            (IsBlocked, [pid, ids]) => {
                let pid = pid.as_i64().map_err(physical_expr::Error::from)?.ok_or_else(sql_error::invalid_row)?;
                let owners = backend_ids(text_arg(ids)?)?;
                let blocked = self.access.instance.engine().blocking_clients(pid as u32)
                    .iter().any(|id| owners.contains(id));
                Ok(ScalarValue::bigint(blocked.into()))
            }
            (CurrentSetting, [name, ..]) =>{let name=name.as_bytes().ok().flatten().ok_or_else(||sql_error::invalid_row())?;

                let Some(key) = Session::parameter_key(name) else {
                    let pending = self.pending().borrow();
                    let settings = pending.as_deref().unwrap_or(&self.session.settings);
                    if let Some(value) = std::str::from_utf8(name).ok().and_then(|n| settings.custom(n)) {
                        return Ok(text(value));
                    }
                    if arguments.get(1).is_some_and(|v|v.as_i64()==Ok(Some(1))) {
                        return Ok(ScalarValue::NULL);
                    }
                    return Err(crate::diagnostic::unknown_variable(name));
                };
                let pending = self.pending().borrow();
                let caller = self.access.settings.map_or(&self.session.settings, |(_, settings)| settings);
                Ok(self.setting(key, pending.as_deref().unwrap_or(caller)))

            }
            (SetConfig,[v,..]) if v.is_null()=> Err(Diagnostic::error(
                SqlState::NULL_VALUE_NOT_ALLOWED,
                "SET requires parameter name",
            )
            .into()),
            (SetConfig, [name, value, local]) =>{let name=name.as_bytes().ok().flatten().ok_or_else(||sql_error::invalid_row())?;

                if self.session.in_parallel() {
                    let key = match Session::custom_name(name)? {
                        Some(custom) => custom.to_string(),
                        None => Session::session_key(name)?.name().to_string(),
                    };
                    return Err(Diagnostic::error(
                        SqlState::INVALID_TRANSACTION_STATE,
                        format!(r#"parameter "{key}" cannot be set during a parallel operation"#),
                    ).into());
                }
                // EXECUTE shares a settings frame for PL SET, but a procedural
                // argument must not enable set_config in this or another input.
                if self.session.procedural_argument.get() {
                    return Err(sql_error::unsupported());
                }
                if let Some(name) = Session::custom_name(name)? {
                    let value = value.as_bytes().map_err(physical_expr::Error::from)?.unwrap_or_default();
                    let value = std::str::from_utf8(value).map_err(|_| sql_error::invalid_row())?;
                    let mut pending = self.pending().borrow_mut();
                    let settings = pending.get_or_insert_with(|| Box::new(self.session.settings.clone()));
                    settings.assign_custom(name, value, local.as_i64() == Ok(Some(1)), true);
                    return Ok(text(value));
                }
                let key = Session::session_key(name)?;
                let mut pending = self.pending().borrow_mut();
                let settings =
                    pending.get_or_insert_with(|| Box::new(self.session.settings.clone()));
                self.session.check_parameter_access(key)?;
                let change = match value.as_bytes().map_err(physical_expr::Error::from)? {
                    None=>None, Some(bytes)=>{
                        let text =
                            std::str::from_utf8(bytes).map_err(|_| sql_error::invalid_row())?;
                        Some(Session::parse_parameter(settings, key, text)?)
                    }
                };
                // A snapshot-only autocommit read has no engine transaction to
                // switch. Its read-only setting expires at statement end.
                if key == Key::TransactionReadOnly
                    && self.access.owner.is_none()
                    && change == Some(variables::Value::Bool(true))
                {
                    settings.assign(key, change, true, true);
                } else if matches!(
                    key,
                    Key::TransactionIsolation | Key::TransactionReadOnly
                ) {
                    let snapshot = self.config.get_or_init(|| self.session.config.snapshot());
                    let current = Session::effective_parameter(
                        key,
                        &snapshot.effective,
                        settings,
                        self.access.owner,
                    );
                    if change.as_ref().unwrap_or_else(|| settings.reset_value(key))
                        != current.as_ref()
                    {
                        return Err(Diagnostic::error(
                            SqlState::ACTIVE_SQL_TRANSACTION,
                            "transaction mode must be set before the first query",
                        )
                        .into());
                    }
                } else {
                    settings.assign(key, change, local.as_i64()==Ok(Some(1)), true);
                    if key == Key::SearchPath {
                        self.schema.take();
                    }
                }
                Ok(self.setting(key, settings))

            }
            _ => Err(sql_error::invalid_row()),
        }
    }
}

impl Calls<'_> {
    /// A scalar with OUT arguments produces the same single row as a
    /// FROM item and as a composite expression.
    fn output_row(&self, function: SessionFunction, arguments: &[ScalarValue], input: TypeInput<'_, '_>) -> error::Result<Vec<ScalarValue>> {
        use SessionFunction::*;
        match (function, arguments) {
            (InputErrorInfo, [value, name]) => input.input_error_fields(value, name),
            (SequenceParameters | SequenceData, [id]) => self.sequence_record(function, id),
            _ => Err(sql_error::invalid_row()),
        }
    }

    fn invoke_set(
        &self,
        function: SessionFunction,
        arguments: &[ScalarValue],
    ) -> Result<Box<dyn Iterator<Item = Vec<ScalarValue>> + Send>, physical_expr::Error> {
        match (function, arguments) {
            (SessionFunction::RegexpSplitTable, [input, pattern, flags @ ..]) => {
                let rows = (|| -> error::Result<_> {
                    let flags = flags.first().map(text_arg).transpose()?.unwrap_or_default();
                    Ok(sql_function::regexp_split(text_arg(input)?, text_arg(pattern)?, flags, true)?)
                })().map_err(function_error)?;
                Ok(Box::new(rows.into_iter().map(|value| vec![system_view::text(value)])))
            }
            (SessionFunction::RegexpMatches, [input, pattern, flags @ ..]) => {
                let rows = (|| -> error::Result<_> {
                    let flags = flags.first().map(text_arg).transpose()?.unwrap_or_default();
                    Ok(sql_function::regexp_matches(text_arg(input)?, text_arg(pattern)?, flags, true)?)
                })().map_err(function_error)?;
                Ok(Box::new(rows.into_iter().map(|group| vec![physical_expr::text_array(group)])))
            }
            (SessionFunction::ShowAllSettings, []) => {
                let pending = self.pending().borrow();
                let caller = self.access.settings.map_or(&self.session.settings, |(_, settings)| settings);
                let rows = Session::settings_rows(
                    self.session.config.as_ref(), pending.as_deref().unwrap_or(caller), self.access.owner,
                    |key, [name, value, context, kind, source, restart, unit, description,
                        boot, reset, min, max, choices]| {
                        vec![name, value, unit, system_view::text(key.category()), description,
                            ScalarValue::NULL, context, kind, source, min, max, choices, boot, reset,
                            ScalarValue::NULL, ScalarValue::NULL, restart]
                    },
                );
                Ok(Box::new(rows.into_iter()))
            }
            (SessionFunction::Keywords, []) => {
                use system_view::text;
                let rows = sql_types::postgres::identifier::keywords().map(|(word, category, bare)| {
                    let desc = match category {
                        "C" => "unreserved (cannot be function or type name)",
                        "R" => "reserved",
                        "T" => "reserved (can be function or type name)",
                        _ => "unreserved",
                    };
                    vec![text(word), text(category), ScalarValue::boolean(bare), text(desc),
                        text(if bare { "can be bare label" } else { "requires AS" })]
                });
                Ok(Box::new(rows))
            }
            (SessionFunction::AvailableExtensions, []) => {
                let rows = catalog::NATIVE_EXTENSIONS.iter().map(|ext| vec![
                    system_view::text(ext.name), system_view::text(ext.version),
                    system_view::text(ext.description),
                ]).chain(crate::extensions::available().into_iter()
                    .filter(|(name, _)| !catalog::NATIVE_EXTENSIONS.iter().any(|ext| ext.name == name))
                    .map(|(name, control)| vec![
                        system_view::text(name), system_view::text(control.version),
                        control.comment.map_or(ScalarValue::NULL, system_view::text),
                    ]));
                Ok(Box::new(rows))
            }
            (SessionFunction::AclExplode, [raw]) => {
                let rows = self.explode_acl(raw).map_err(function_error)?;
                Ok(Box::new(rows.into_iter()))
            }
            (SessionFunction::TimeZoneNames, []) => {
                let rows = sql_function::time_zone_names(self.session.transaction_timestamp)?;
                Ok(Box::new(rows))
            }
            (SessionFunction::OptionsToTable, [raw]) => {
                let raw = text_arg(raw).map_err(function_error)?;
                let options = sql_types::postgres::decode_text_array(raw).ok_or(physical_expr::Error::InvalidText)?;
                let rows = options.into_iter().map(|option| {
                    let (name, value) = option.split_once('=').unwrap_or((&option, ""));
                    vec![system_view::text(name), system_view::text(value)]
                });
                Ok(Box::new(rows))
            }
            (SessionFunction::InputErrorInfo | SessionFunction::SequenceParameters | SessionFunction::SequenceData, args) => {
                let row = self.output_row(function, args, self.type_input()).map_err(function_error)?;
                Ok(Box::new(std::iter::once(row)))
            }
            (SessionFunction::PartitionTree, [id]) => {
                let id = oid_arg(id).map_err(function_error)?;
                let rows = self.access.resolver().and_then(|r| Ok(r.partition_tree(id)?))
                    .map_err(function_error)?;
                Ok(Box::new(rows.into_iter().map(|(id, parent, leaf, level)| vec![
                    ScalarValue::bigint(id.into()), parent.map_or(ScalarValue::NULL, |oid| ScalarValue::bigint(oid.into())),
                    ScalarValue::bigint(leaf.into()), ScalarValue::bigint(level),
                ])))
            }
            (op @ (SessionFunction::JsonEach | SessionFunction::JsonEachText | SessionFunction::JsonObjectKeys
                | SessionFunction::JsonbEach | SessionFunction::JsonbEachText | SessionFunction::JsonbObjectKeys
                | SessionFunction::JsonArrayElements | SessionFunction::JsonArrayElementsText
                | SessionFunction::JsonbArrayElements | SessionFunction::JsonbArrayElementsText), [raw]) => {
                let Some(bytes) = raw.as_bytes().map_err(physical_expr::Error::from)? else {
                    return Ok(Box::new(std::iter::empty()));
                };
                let input = std::str::from_utf8(bytes).map_err(|_| physical_expr::Error::InvalidText)?;
                json::iterate(op, input.trim_start())
            }
            (SessionFunction::GenerateSubscripts(ty), [raw, dim, rest @ ..]) => {
                let empty = || Box::new(std::iter::empty()) as Box<dyn Iterator<Item = Vec<ScalarValue>> + Send>;
                if arguments.iter().any(ScalarValue::is_null) {
                    return Ok(empty());
                }
                let dim = dim.as_i64()?.ok_or(physical_expr::Error::TypeMismatch)?;
                let input = std::str::from_utf8(raw.as_bytes()?.ok_or(physical_expr::Error::TypeMismatch)?)
                    .map_err(|_| physical_expr::Error::InvalidText)?;
                let dims = sql_types::postgres::Array::visit(input, ty, |_| Some(()))
                    .ok_or(physical_expr::Error::InvalidText)?;
                let Some(d) = dim.checked_sub(1).and_then(|i| dims.get(i as usize)) else {
                    return Ok(empty());
                };
                let reverse = match rest {
                    [] => false,
                    [flag] => flag.as_i64()? == Some(1),
                    _ => return Err(physical_expr::Error::InvalidProgram),
                };
                let (first, len) = (d.lower, d.len);
                Ok(Box::new((0..len).map(move |i| {
                    let index = first + if reverse { len - 1 - i } else { i };
                    vec![ScalarValue::integer(index)]
                })))
            }
            (SessionFunction::Unnest(ty), [raw]) => {
                let values = unnest_values(raw, ty)?;
                Ok(Box::new(values.into_iter().map(|value| vec![value])))
            }
            (SessionFunction::ExpandArray(ty), [raw]) => {
                let values = unnest_values(raw, ty)?;
                let count = i32::try_from(values.len()).map_err(|_| physical_expr::Error::InvalidText)?;
                Ok(Box::new((1..=count).zip(values).map(|(position, value)| {
                    vec![value, ScalarValue::integer(position)]
                })))
            }
            (SessionFunction::SnapshotXip(format), [value]) => {
                let raw = text_arg(value).map_err(function_error)?;
                let snap = sql_types::postgres::PgSnapshot::parse(raw).ok_or(physical_expr::Error::InvalidText)?;
                Ok(Box::new(snap.xip.into_iter().map(move |id| vec![ScalarValue::bigint(format.encode(id))])))
            }
            (SessionFunction::GenerateSeries, [start, end, rest @ ..]) => {
                let integer = |value: &ScalarValue| value.as_i64()?.ok_or(physical_expr::Error::TypeMismatch);
                let start = integer(start)?;
                let end = integer(end)?;
                let step = match rest {
                    [] => 1,
                    [step] => integer(step)?,
                    _ => return Err(physical_expr::Error::TypeMismatch),
                };
                if step == 0 {
                    return Err(physical_expr::Error::Function(Box::new(Diagnostic::error(
                        SqlState::INVALID_PARAMETER_VALUE, "step size cannot equal zero",
                    ))));
                }
                // Crossing the signed boundary ends the series, including when
                // the last requested element is exactly INT64_MIN or INT64_MAX.
                let rows = std::iter::successors(Some(start), move |v| v.checked_add(step))
                    .take_while(move |&v| if step > 0 { v <= end } else { v >= end })
                    .map(|v| vec![ScalarValue::bigint(v)]);
                Ok(Box::new(rows))
            }
            (SessionFunction::PartitionAncestors, [id]) =>{let id=id.as_i64().ok().flatten().ok_or_else(||physical_expr::Error::TypeMismatch)?;

                let rows = self
                    .access
                    .resolver()
                    .and_then(|resolver| Ok(resolver.ancestors(catalog::Oid(id as u32))?))
                    .map_err(function_error)?;
                Ok(Box::new(rows.into_iter().map(|oid| vec![ScalarValue::bigint(oid.into())])))

            }
            _ => Err(physical_expr::Error::InvalidProgram),
        }
    }

}

impl ExecutionServices for Calls<'_> {
    fn column_cache(&self) -> column_batch::VectorCache {
        column_batch::VectorCache::with_account(0, Arc::new(self.access.memory.clone()))
    }

    fn mark_sleeping(&self, sleeping: bool) {
        if let Some(activity) = self.session.backend_activity.as_ref() {
            activity.sleeping.store(sleeping, std::sync::atomic::Ordering::Relaxed);
        }
    }

    fn session_value(
        &self, function: SessionFunction, arguments: &[ScalarValue], caller: &FunctionContext<'_>,
    ) -> Option<Result<ScalarValue, FunctionError>> {
        Some(self.invoke_at(function, arguments, caller.control, caller.batch_row)
            .map_err(|error| self.service_failure(error)))
    }

    fn execute(
        &self, function: SessionFunction, context: &FunctionContext<'_>,
        input: sql_function::FunctionInput<'_>, output: &mut column_batch::ColumnWriter<'_>,
    ) -> Result<(), FunctionError> {
        let control = context.control;
        if let SessionFunction::Wasm { oid, .. } = function {
            return self.execute_wasm(oid, control, input, output).map_err(|error| self.service_failure(error));
        }
        let result = output.sql_type();
        input.for_each_row(control, output, |position, args| {
            if let SessionFunction::JsonPopulate { mode, target, .. } = function {
                return TypeInput { calls: self, control, batch_row: Some((position, input.cache())) }
                    .populate_scalar(target, mode, args, Some(result))
                    .map_err(|e| self.service_failure(e));
            }
            let value = self.invoke_at(function, args, control, Some((position, input.cache())))
                .map_err(|error| self.service_failure(error))?;
            if !value.is_null()
                && result.is_composite()
                && matches!(function, SessionFunction::Stored(_))
            {
                let resolver = self
                    .access
                    .resolver()
                    .map_err(|e| self.service_failure(e))?;
                self.returned_records
                    .borrow_mut()
                    .observe(resolver, result.oid())
                    .map_err(|e| self.service_failure(e))?;
            }
            Ok(value)
        })
    }

    fn call_set(&self, function: SessionFunction, arguments: &[ScalarValue], result: &sql_types::SqlType,
        fields: &[(String, Oid)], argument_type: &dyn Fn(usize) -> Oid,
        memory: &dyn column_batch::MemoryAccount) -> Result<sql_function::SetRows, FunctionError> {
        if let SessionFunction::Stored(call) = function {
            let mut charge = memory.reserve_bytes(0)?;
            let mut retained = 0usize;
            let mut reserve = |bytes| {
                let Some(total) = retained.checked_add(bytes) else { return false };
                if charge.resize(total).is_err() { return false; }
                retained = total;
                true
            };
            let set = sql_function::SetContext { fields, argument_type, reserve: &mut reserve };
            let rows = self.invoke_routine_set(call, arguments, set, result)
                .map_err(|e| self.service_failure(e))?;
            // SQL and PL/pgSQL reserve the backing Vec and each row separately.
            // IntoIter transfers ownership of the row to the caller. Keep only
            // the slots and remaining payloads charged across a suspended FETCH.
            let mut pending = Some((rows.into_iter(), charge));
            return Ok(Box::new(std::iter::from_fn(move || {
                let (rows, charge) = pending.as_mut()?;
                let Some(row) = rows.next() else {
                    pending = None;
                    return None;
                };
                let bytes = row.iter().fold(row.capacity() * size_of::<ScalarValue>(), |total, value| {
                    total.saturating_add(value.retained_payload_bytes())
                });
                retained = retained.saturating_sub(bytes);
                if rows.len() == 0 {
                    pending = None;
                    return Some(Ok(row));
                }
                Some(charge.resize(retained).map(|()| row).map_err(FunctionError::from))
            })));
        }
        if function == SessionFunction::UnnestArrays {
            let mut columns = Vec::with_capacity(arguments.len());
            let mut length = 0;
            for (index, arg) in arguments.iter().enumerate() {
                let array_type = argument_type(index);
                let values = unnest_values(arg, array_type).map_err(|e| self.service_failure(e.into()))?;
                length = length.max(values.len());
                columns.push(values.into_iter());
            }
            // Construct padding only for rows the caller actually fetches.
            return Ok(Box::new((0..length).map(move |_| {
                Ok(columns.iter_mut().map(|column| column.next().unwrap_or(ScalarValue::NULL)).collect())
            })));
        }
        if let (SessionFunction::StringToTable, [input, delimiter, rest @ ..]) = (function, arguments) {
            let bytes = arguments.iter().try_fold(0usize, |total, value| {
                let len = value.as_bytes()?.map_or(0, <[u8]>::len);
                total.checked_add(len).ok_or(FunctionError::ProgramLimit)
            })?;
            let charge = memory.reserve_bytes(bytes)?;
            let rows = split_text(input, delimiter, rest, Some(charge))
                .map_err(|error| self.service_failure(error))?;
            return Ok(Box::new(rows.map(|part| Ok(vec![part.map_or(ScalarValue::NULL, system_view::text)]))));
        }
        if let (SessionFunction::Unnest(oid), [raw]) = (function, arguments) {
            if !oid.is_builtin() || oid == Oid::RECORD_ARRAY {
                let input = text_arg(raw).map_err(|e| self.service_failure(e))?;
                let array = sql_types::postgres::Array::parse(input, Oid::TEXT_ARRAY)
                    .ok_or_else(|| self.service_failure(physical_expr::Error::InvalidText.into()))?;
                let fields = result
                    .record_fields()
                    .map(|fields| fields.iter().map(|(_, ty)| ty.clone()).collect::<Vec<_>>());
                let mut rows = Vec::with_capacity(array.elements.len());
                for item in array.elements {
                    let value = item.map_or(ScalarValue::NULL, system_view::text);
                    let row = match &fields {
                        Some(types) => physical_expr::record::expand(&value, types.clone())
                            .map_err(|e| self.service_failure(e.into()))?,
                        None => vec![value],
                    };
                    rows.push(Ok(row));
                }
                return Ok(Box::new(rows.into_iter()));
            }
        }
        if let SessionFunction::JsonPopulate { mode, target, .. } = function {
            let rows = self.type_input().populate_rows(target, mode, arguments, result).map_err(|e| self.service_failure(e))?;
            return Ok(Box::new(rows.into_iter().map(Ok)));
        }
        if let SessionFunction::NumericSeries = function {
            return sql_function::numeric_series(arguments);
        }
        if let SessionFunction::TimestampSeries { zoned } = function {
            let clock = zoned.then(|| Box::new(self.clock.clone()) as Box<dyn values::TimestampTimeZone>);
            return sql_function::timestamp_series(arguments, clock);
        }
        let rows = self.invoke_set(function, arguments).map_err(|error| self.service_failure(error.into()))?;
        Ok(Box::new(rows.map(Ok)))
    }

    fn composite_types(&self, oid: Oid) -> Result<Vec<sql_types::SqlType>, FunctionError> {
        let fields = self
            .access
            .resolver()
            .and_then(|resolver| {
                let base = match resolver.domain_type(oid)? {
                    Some(domain) if domain.base_type().is_composite() => domain.base_type().oid(),
                    Some(_) => return Ok(Vec::new()),
                    None => oid,
                };
                Ok(resolver.composite_fields(base)?)
            })
            .map_err(|err| self.service_failure(err))?;
        Ok(fields.into_iter().map(|(_, ty)| ty).collect())
    }

    fn transaction_micros(&self) -> Option<i64> {
        Some(self.session.transaction_timestamp)
    }

    fn date_order(&self) -> sql_types::postgres::DateOrder {
        let pending = self.pending().borrow();
        let settings = pending.as_deref().unwrap_or(&self.session.settings);
        let Some(variables::Value::Text(style)) = settings.get(Key::DateStyle) else { unreachable!() };
        sql_types::postgres::DateOrder::from_style(style)
    }

    fn bytea_escape(&self) -> bool {
        let pending = self.pending().borrow();
        let settings = pending.as_deref().unwrap_or(&self.session.settings);
        matches!(settings.get(Key::ByteaOutput), Some(variables::Value::Text(value)) if value == "escape")
    }

    fn interval_style(&self) -> &'static str {
        let pending = self.pending().borrow();
        let settings = pending.as_deref().unwrap_or(&self.session.settings);
        let Some(variables::Value::Text(style)) = settings.get(Key::IntervalStyle) else { unreachable!() };
        match &style[..] {
            "postgres_verbose" => "postgres_verbose",
            "sql_standard" => "sql_standard",
            "iso_8601" => "iso_8601",
            _ => "postgres",
        }
    }

    fn date_style(&self) -> sql_types::postgres::DateStyle {
        let pending = self.pending().borrow();
        let settings = pending.as_deref().unwrap_or(&self.session.settings);
        let Some(variables::Value::Text(style)) = settings.get(Key::DateStyle) else { unreachable!() };
        sql_types::postgres::DateStyle::parse(style)
    }

    fn text_search_config(&self) -> sql_types::postgres::SearchConfig {
        use sql_types::postgres::SearchConfig;
        let pending = self.pending().borrow();
        let settings = pending.as_deref().unwrap_or(&self.session.settings);
        let Some(variables::Value::Text(name)) = settings.get(Key::DefaultTextSearchConfig) else { unreachable!() };
        match name.as_ref() {
            "pg_catalog.simple" => SearchConfig::Simple,
            _ => SearchConfig::English,
        }
    }

    fn max_stack_depth_kb(&self) -> usize {
        let pending = self.pending().borrow();
        let settings = pending.as_deref().unwrap_or(&self.session.settings);
        let Some(variables::Value::Integer(kb)) = settings.get(Key::MaxStackDepth) else { unreachable!() };
        *kb as usize
    }

    fn time_zone(&self) -> Option<&dyn values::TimestampTimeZone> {
        Some(&self.clock)
    }

    fn next_value(&self, oid: Oid) -> Result<i64, FunctionError> {
        self.access.next_sequence_value(oid, &self.counters, &self.session.sequences, self.session.in_parallel())
            .map_err(|error| self.service_failure(error))
    }

    fn serial_sequence(&self, name: &str, column: &str) -> Result<ScalarValue, FunctionError> {
        self.access.serial_sequence(name, column).map_err(|error| self.service_failure(error))
    }

    fn relation_reference(&self, value: &ScalarValue) -> Result<ScalarValue, FunctionError> {
        self.names.convert(value, self.pending().borrow().as_deref()).map_err(|error| self.service_failure(error))
    }

    fn view_definition(&self, value: &ScalarValue, pretty: bool) -> Result<ScalarValue, FunctionError> {
        system_view::definition(self.access, value, pretty).map_err(|error| self.service_failure(error.into()))
    }

    fn creation_namespace(&self) -> Result<Option<&str>, FunctionError> {
        if let Some(namespace) = self.namespace.get() {
            return Ok(namespace.as_deref());
        }
        let namespace = self
            .access
            .resolver()
            .and_then(|resolver| Ok(resolver.current_schema()?))
            .map_err(|error| self.service_failure(error))?;
        Ok(self
            .namespace
            .get_or_init(|| namespace.map(str::to_owned))
            .as_deref())
    }

    fn client_is_blocked_by(&self, client_id: u32, owners: &[u32]) -> Result<bool, FunctionError> {
        Ok(self
            .access
            .instance
            .engine()
            .blocking_clients(client_id).iter().any(|id| owners.contains(id)))
    }

    fn pl_return_context(&self, oid: Oid) -> Option<String> {
        // Compiled scalar PL routines have no interpreter frame. Recover
        // their RETURN location only on an error, using the active catalog.
        let resolver = self.access.resolver().ok()?;
        let name = resolver.object_name(Oid::REGPROCEDURE, oid).ok()?;
        let source = resolver.plpgsql_source(oid).ok()?;
        let program = parser::anonymous_block(source.as_bytes(), parser::StackBounds { low: 0, high: usize::MAX })?;
        let parser::BlockStatement::Return { offset, .. } = program.last()? else { return None };
        let line = 1 + source.as_bytes().get(..*offset)?.iter().filter(|&&b| b == b'\n').count();
        Some(format!("PL/pgSQL function {name} line {line} at RETURN"))
    }

    fn procedure_label(&self, function_oid: Oid) -> Result<Cow<'_, str>, FunctionError> {
        self.procedure_labels()
            .map(|labels| match labels {
                Cow::Borrowed(labels) => labels.label(function_oid),
                Cow::Owned(labels) => Cow::Owned(labels.label(function_oid).into_owned()),
            })
            .map_err(|error| self.service_failure(error))
    }
}

fn function_error(error: error::Error) -> physical_expr::Error {
    let report = crate::into_diagnostic(error).unwrap_or_else(|cause| {
        Diagnostic::error(SqlState::INTERNAL_ERROR, "session function failed").with_log_detail(cause.to_string())
    });
    physical_expr::Error::Function(Box::new(report))
}

impl Session {
    /// The frontend probe can touch a socket and take a lock. Share the same
    /// clock sample as deadline checks and throttle polling across workers.
    pub(crate) fn cancellation_probe(&self) -> impl Fn(Instant) -> bool + Sync + use<> {
        const POLL_INTERVAL_MS: u64 = 10;
        let check = self.disconnected.clone();
        let started = Instant::now();
        let next_poll = AtomicU64::new(0);
        move |now| {
            let elapsed = now.saturating_duration_since(started).as_millis() as u64;
            let next = next_poll.load(Ordering::Relaxed);
            elapsed >= next
                && next_poll
                    .compare_exchange(
                        next,
                        elapsed + POLL_INTERVAL_MS,
                        Ordering::Relaxed,
                        Ordering::Relaxed,
                    )
                    .is_ok()
                && check()
        }
    }

    pub(super) fn statement_limits<'a>(
        &self, control: ExecContext<'a>, settings: &variables::SessionSettings,
        active: &'a std::sync::atomic::AtomicUsize,
    ) -> ExecContext<'a> {
        let workers = if self.in_parallel() { 0 } else { settings.max_parallel_workers() };
        control.with_hash_target(settings.hash_mem_bytes()).with_worker_limit(workers, active)
    }

    pub(super) fn read_control<'a>(
        &self,
        probe: &'a (dyn Fn(Instant) -> bool + Sync),
        active: &'a std::sync::atomic::AtomicUsize,
    ) -> ExecContext<'a> {
        if let Some(worker) = &self.worker {
            let control = match worker.deadline {
                Some(at) if Some(at) == worker.transaction_deadline => ExecContext::transaction_deadline(at, None),
                Some(at) => ExecContext::new(at, None),
                None => ExecContext::default(),
            };
            return self.statement_limits(control.with_cancellation_probe(probe), self.execution_settings(), active);
        }
        let statement = self
            .timeout(variables::Key::StatementTimeout)
            .and_then(|timeout| Instant::now().checked_add(timeout));
        let transaction = self.active.as_ref().map_or(self.implicit_deadline, engine::Transaction::deadline);
        let control = match (statement, transaction) {
            (Some(end), Some(transaction)) if transaction <= end => {
                ExecContext::transaction_deadline(transaction, None)
            }
            (Some(end), _) => ExecContext::new(end, None),
            (None, Some(transaction)) => ExecContext::transaction_deadline(transaction, None),
            (None, None) => ExecContext::default(),
        };
        self.statement_limits(control.with_cancellation_probe(probe), self.execution_settings(), active)
    }

    pub(super) fn publish_read(
        &mut self,
        changes: Option<Box<SessionSettings>>,
        control: ExecContext<'_>,
    ) -> error::Result<()> {
        if changes.is_some() {
            control.check()?;
            // A short query can finish inside one polling interval.
            if (self.disconnected)() {
                return Err(executor::ReadInterruption::Cancelled.into());
            }
            self.publish_settings(changes)?;
        }
        Ok(())
    }

    pub(super) fn publish_settings(&mut self, changes: Option<Box<SessionSettings>>) -> error::Result<()> {
        if let Some(mut settings) = changes {
            if self.active.is_none() {
                settings.finish(true);
            }
            let timeout = variables::Key::TransactionTimeout;
            let changed = self.settings.get(timeout) != settings.get(timeout);
            self.settings = *settings;
            if changed {
                self.refresh_transaction_timeout()?;
            }
        }
        Ok(())
    }
}
