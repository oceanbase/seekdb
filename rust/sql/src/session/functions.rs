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

//! Function services for one execution attempt. Cached lookups live only as
//! long as the snapshot, and successful execution returns only setting changes.

use super::Session;
use crate::{catalog::ProcedureLabels, rows::Access, SelectColumn};
use executor::ExecContext;
use scalar::{EvalContext, ExecControl, ExpressionState};
use sql_function::{ExecutionServices, FunctionContext, FunctionError};
use sql_session::{SessionChanges, StatementSession};
use sql_types::Oid;
use std::borrow::Cow;
use std::cell::{OnceCell, RefCell};
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc,
};
use std::time::Instant;
use values::ScalarValue;

pub(crate) struct Functions<'a> {
    access: &'a Access<'a>,
    session: StatementSession<'a>,
    control: ExecControl<'a>,
    expressions: ExpressionState,
    namespace: OnceCell<Option<String>>,
    labels: OnceCell<Arc<ProcedureLabels>>,
    service_error: RefCell<Option<error::Error>>,
    #[cfg(test)]
    namespace_loads: std::cell::Cell<usize>,
    #[cfg(test)]
    label_loads: std::cell::Cell<usize>,
}

impl<'a> Functions<'a> {
    pub(crate) fn new(access: &'a Access<'a>) -> Self {
        Self {
            access,
            session: access.state.begin_statement(),
            control: ExecControl::default(),
            expressions: ExpressionState::default(),
            namespace: OnceCell::new(),
            labels: OnceCell::new(),
            service_error: RefCell::new(None),
            #[cfg(test)]
            namespace_loads: Default::default(),
            #[cfg(test)]
            label_loads: Default::default(),
        }
    }

    pub(crate) fn context(&self) -> EvalContext<'_> {
        let functions = FunctionContext {
            session: &self.session,
            services: self,
            control: &self.control,
        };
        EvalContext::new(functions, &self.expressions, self.control)
    }

    pub(super) fn changes(self) -> SessionChanges {
        self.session.into_changes()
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

    fn procedure_labels(&self) -> error::Result<&Arc<ProcedureLabels>> {
        if let Some(labels) = self.labels.get() {
            return Ok(labels);
        }
        #[cfg(test)]
        self.label_loads.set(self.label_loads.get() + 1);
        let labels = ProcedureLabels::load(self.access.resolver()?)?;
        Ok(self.labels.get_or_init(|| Arc::new(labels)))
    }

    /// Only a non-null regproc value sent in this batch needs display names.
    /// The prepared metadata and reusable plan columns never retain the map.
    pub(crate) fn output_columns<'columns>(
        &self,
        columns: &'columns [SelectColumn],
        batch: &[Vec<ScalarValue>],
    ) -> error::Result<Cow<'columns, [SelectColumn]>> {
        let mut output = Cow::Borrowed(columns);
        for (index, column) in columns.iter().enumerate() {
            if column.descriptor.sql_type.oid() == Oid::REGPROC
                && batch
                    .iter()
                    .any(|row| row.get(index).is_some_and(|value| !value.is_null()))
            {
                output.to_mut()[index].procedure_labels = Some(self.procedure_labels()?.clone());
            }
        }
        Ok(output)
    }
}

impl ExecutionServices for Functions<'_> {
    fn creation_namespace(&self) -> Result<Option<&str>, FunctionError> {
        if let Some(namespace) = self.namespace.get() {
            return Ok(namespace.as_deref());
        }
        #[cfg(test)]
        self.namespace_loads.set(self.namespace_loads.get() + 1);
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
            .client_is_blocked_by(client_id, owners))
    }

    fn procedure_label(&self, function_oid: Oid) -> Result<Cow<'_, str>, FunctionError> {
        self.procedure_labels()
            .map(|labels| labels.label(function_oid))
            .map_err(|error| self.service_failure(error))
    }
}

impl Session {
    /// The frontend probe can touch a socket and take a lock. Share the same
    /// clock sample as deadline checks and throttle polling across workers.
    pub(super) fn cancellation_probe(&self) -> impl Fn(Instant) -> bool + Sync + use<> {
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

    pub(super) fn read_control<'a>(
        &self,
        probe: &'a (dyn Fn(Instant) -> bool + Sync),
    ) -> ExecContext<'a> {
        let statement = self
            .timeout(variables::Key::QueryTimeout)
            .and_then(|timeout| Instant::now().checked_add(timeout));
        let transaction = self.active.as_ref().and_then(engine::Transaction::deadline);
        let control = match (statement, transaction) {
            (Some(end), Some(transaction)) if transaction <= end => {
                ExecContext::transaction_deadline(transaction, None)
            }
            (Some(end), _) => ExecContext::new(end, None),
            (None, Some(transaction)) => ExecContext::transaction_deadline(transaction, None),
            (None, None) => ExecContext::default(),
        };
        control.with_cancellation_probe(probe)
    }

    pub(super) fn publish_read(
        &mut self,
        changes: SessionChanges,
        control: ExecContext<'_>,
    ) -> error::Result<()> {
        if !changes.is_empty() {
            control.check()?;
            // A short query can finish inside one polling interval.
            if (self.disconnected)() {
                return Err(executor::ReadInterruption::Cancelled.into());
            }
            self.publish_settings(changes);
        }
        Ok(())
    }

    pub(super) fn publish_settings(&mut self, changes: SessionChanges) {
        self.state.publish(changes, self.active.is_some());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{compile_read, parse, tests::Instance};
    use crate::{catalog::Parameters, system_view::text, Statement};
    use std::num::NonZeroUsize;
    use variables::instance::Config;

    #[test]
    fn snapshot_services_load_only_for_evaluated_values() {
        let directory = tempfile::tempdir().unwrap();
        let instance = Instance::open(directory.path()).unwrap();
        let config =
            Config::open(&directory.path().join("etc/test.conf"), Default::default()).unwrap();
        let mut session = Session::new(instance.main, Arc::new(config), || false, 1);
        session.start(None).unwrap();
        let access = session.read_access().unwrap();

        let run = |source: &[u8], functions: &Functions<'_>| {
            let parsed = parse(source, session.compile_settings()).unwrap();
            let Statement::Select { query, .. } = parsed.classify().unwrap() else {
                panic!()
            };
            let plan = compile_read(&access, query, Parameters::Simple).unwrap();
            let mut rows = Vec::new();
            plan.execute(
                &[],
                &access,
                Default::default(),
                functions.context(),
                |mut batches| {
                    while let Some(batch) = batches.next_batch(NonZeroUsize::MIN)? {
                        let columns = functions.output_columns(plan.columns(), &batch)?;
                        if columns[0].descriptor.sql_type.oid() == Oid::REGPROC
                            && !batch[0][0].is_null()
                        {
                            let labels = columns[0].procedure_labels.as_ref().unwrap();
                            assert!(Arc::ptr_eq(labels, functions.labels.get().unwrap()));
                            assert!(plan.columns()[0].procedure_labels.is_none());
                        }
                        rows.extend(batch);
                    }
                    Ok(())
                },
            )
            .unwrap();
            rows
        };
        let ordinary = Functions::new(&access);
        assert_eq!(run(b"SELECT lower('ABC')", &ordinary), [vec![text("abc")]]);
        assert_eq!(ordinary.namespace_loads.get(), 0);
        assert_eq!(ordinary.label_loads.get(), 0);
        assert!(ordinary.changes().is_empty());

        let skipped = Functions::new(&access);
        let rows = run(
            b"SELECT CASE WHEN false THEN current_schema() ELSE NULL END,
            CASE WHEN false THEN concat(65::regproc) ELSE 'ok' END, NULL::regproc",
            &skipped,
        );
        assert_eq!(
            rows,
            [vec![ScalarValue::NULL, text("ok"), ScalarValue::NULL]]
        );
        assert_eq!(skipped.namespace_loads.get(), 0);
        assert_eq!(skipped.label_loads.get(), 0);

        let reached = Functions::new(&access);
        let rows = run(
            b"SELECT 65::regproc, (65::regproc)::text, concat(65::regproc),
            current_schema(), current_schema() FROM pg_proc LIMIT 100",
            &reached,
        );
        assert_eq!(rows.len(), 100);
        assert_eq!(
            &rows[0][1..],
            &[
                text("int4eq"),
                text("int4eq"),
                text("public"),
                text("public")
            ]
        );
        assert_eq!(reached.namespace_loads.get(), 1);
        assert_eq!(reached.label_loads.get(), 1);
    }
}
