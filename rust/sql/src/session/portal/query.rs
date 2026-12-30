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

use super::{Motion, Portals, Rows};
use crate::rows::{Access, Binding, BindingId, DeferredChecks};
use crate::session::{
    spi::{Run, Spi},
    ReadExecution, ReadPlan, Session,
};
use executor::{ExecContext, QueryExecution};
use std::cell::RefCell;
use values::ScalarValue;

pub(in crate::session) struct QueryPlan<'a> {
    pub plan: ReadPlan,
    pub parameters: Vec<ScalarValue>,
    pub access: Access<'a>,
    pub casts: crate::session::record::RecordCasts,
    pub locator: Option<catalog::RelationVersion>,
}

type Stream = QueryExecution<BindingId, catalog::Oid, error::Error>;

enum Execution {
    Stream(Box<Stream>),
    Point(std::sync::Arc<ReadPlan>, Option<ScalarValue>),
}

pub(in crate::session) struct Query {
    execution: Execution,
    common: Vec<crate::rows::CommonRows>,
    common_memory: executor::Reservation,
    bindings: Vec<Binding>,
    snapshot: engine::Snapshot,
    casts: crate::session::record::RecordCasts,
}

impl Portals {
    pub(in crate::session) fn hold_pinned(
        &self,
        session: &Session,
        owner: &engine::Transaction,
        pending: &mut DeferredChecks,
        run: Run<'_>,
    ) -> error::Result<()> {
        let pinned = self
            .entries
            .borrow()
            .iter()
            .filter(|(_, entry)| {
                entry.pinned && entry.data.as_ref().is_some_and(|rows| rows.query.is_some())
            })
            .map(|(name, entry)| (name.clone(), entry.id))
            .collect::<Vec<_>>();
        for (name, id) in pinned {
            self.with_rows(&name, id, |rows| {
                let (scroll, position) = (rows.scroll, rows.position);
                rows.scroll = true;
                let result = rows.resume(
                    session,
                    Some(owner),
                    Some(pending),
                    run,
                    Motion::Traverse(i64::MAX),
                    true,
                );
                rows.scroll = scroll;
                rows.position = position;
                result.map(|_| ())
            })?;
        }
        self.entries.borrow_mut().retain(|_, entry| {
            if !entry.pinned {
                if let Some(rows) = &entry.data {
                    self.used.set(self.used.get() - rows.bytes);
                }
            }
            entry.pinned
        });
        Ok(())
    }

    pub(in crate::session) fn open_query(
        &self,
        name: &str,
        source: &[u8],
        query: QueryPlan<'_>,
        scroll: Option<bool>,
        pinned: bool,
        control: ExecContext<'_>,
    ) -> error::Result<u64> {
        let QueryPlan {
            plan,
            parameters,
            access,
            casts,
            locator,
        } = query;
        let scroll = scroll.unwrap_or_else(|| plan.supports_backward_scan());
        let binding_bytes = access.bindings.borrow().capacity() * size_of::<Binding>();
        let bytes =
            Query::STREAM_BYTES + super::row_bytes(&parameters) + binding_bytes;
        let id = self.open(name, source, plan.columns(), locator, scroll, pinned, control)?;
        // A failed OPEN must not reserve a name or leak the entry's charge.
        let result = self.with_rows(name, id, |rows| {
            self.charge(bytes, control)?;
            rows.bytes += bytes;
            rows.query = Some(Box::new(Query::start(ReadExecution::Ordinary(plan, parameters), &access, casts, control)));
            Ok(id)
        });
        if result.is_err() {
            self.close(name, true)?;
        }
        result
    }
}

impl Rows {
    pub(in crate::session) fn resume(
        &mut self,
        session: &Session,
        owner: Option<&engine::Transaction>,
        pending: Option<&mut DeferredChecks>,
        run: Run<'_>,
        motion: Motion,
        is_move: bool,
    ) -> error::Result<u64> {
        let control = run.control;
        let portals = &session.portals;
        let Some(mut query) = self.query.take() else {
            return self.advance(
                portals,
                control,
                motion,
                is_move,
                || Err(sql_error::invalid_row()),
            );
        };
        let current = run.settings.borrow().clone();
        let settings = current.as_deref().unwrap_or(&session.settings);
        let access = query.access(session, owner, settings, Some(run.settings))?;
        let spi = Spi::new(session, &access, run, pending.is_some());
        let Execution::Stream(stream) = &mut query.execution else { return Err(sql_error::invalid_row()) };
        let n = spi.evaluate(|eval| {
            self.advance(portals, control, motion, is_move, || {
                stream.next(&access, control, eval)
            })
        })?;
        spi.publish(pending);
        if !self.complete {
            query.bindings = access.bindings.into_inner();
            self.query = Some(query);
        }
        Ok(n)
    }
}

impl Query {
    pub(in crate::session) const STREAM_BYTES: usize = size_of::<Self>() + size_of::<Stream>();

    pub(in crate::session) fn start(
        execution: ReadExecution, access: &Access<'_>,
        casts: crate::session::record::RecordCasts, control: ExecContext<'_>,
    ) -> Self {
        Self {
            execution: match execution {
                ReadExecution::Point(plan, value) => Execution::Point(plan, Some(value)),
                ReadExecution::Ordinary(plan, values) | ReadExecution::Prepared(plan, values, _) =>
                    Execution::Stream(Box::new(Stream::start(
                        plan.into_physical(), values, &access.memory.for_execution(control),
                    ))),
            },
            common: Vec::new(),
            common_memory: access.memory.for_execution(control).reserve(),
            bindings: access.bindings.take(),
            snapshot: access.snapshot.clone(),
            casts,
        }
    }

    pub(in crate::session) fn retain_common(&mut self, common: Vec<crate::rows::CommonRows>) -> error::Result<()> {
        for input in &common {
            for row in input.rows.iter() { self.common_memory.grow(super::row_bytes(row))?; }
        }
        self.common = common;
        Ok(())
    }

    fn access<'a>(
        &mut self, session: &'a Session, owner: Option<&'a engine::Transaction>,
        settings: &'a variables::SessionSettings,
        statement_settings: Option<&'a crate::session::functions::AttemptSettings>,
    ) -> error::Result<Access<'a>> {
        let access = Access {
            memory: &session.memory,
            statement: None, prepared: Some(&session.statements),
            cursors: Some(crate::session::cursor::View { sql: &session.activity.cursors, procedural: &session.portals }),
            common: &[], transition_tables: &[],
            transaction_micros: Some(session.transaction_timestamp),
            statement_settings,
            settings: Some((session.config.as_ref(), settings)),
            path: session.path_for(settings),
            snapshot_dependent: None,
            bindings: RefCell::new(std::mem::take(&mut self.bindings)),
            instance: &session.instance,
            reads: None,
            owner,
            snapshot: self.snapshot.clone(),
        };
        self.casts.validate_live(&access)?;
        Ok(access)
    }

    pub(in crate::session) fn read(
        &mut self, session: &mut Session, columns: &[crate::SelectColumn],
        batch_size: std::num::NonZeroUsize, limit: usize,
        mut emit: impl FnMut(&[crate::SelectColumn], Vec<Vec<ScalarValue>>, crate::ObjectNames<'_>) -> error::Result<()>,
    ) -> error::Result<usize> {
        let probe = session.cancellation_probe();
        let active_workers = session.instance.active_workers.clone();
        let control = session.read_control(&probe, &active_workers).with_sort_target(session.sort_target());
        let checks = RefCell::default();
        let mut access = self.access(session, session.active.as_ref(), &session.settings, None)?;
        access.common = &self.common;
        let functions = crate::session::functions::Calls::new(session, &access).with_checks(&checks);
        let count = functions.evaluate(|eval| {
            let mut count = 0;
            while count < limit {
                control.check()?;
                let demand = batch_size.get().min(limit - count);
                let mut batch = executor::RowBatch::new(std::num::NonZeroUsize::new(demand).unwrap());
                match &mut self.execution {
                    Execution::Stream(stream) => stream.read_into(&access, control, eval, &mut batch)?,
                    Execution::Point(plan, key) => {
                        let Some(value) = key.take() else { break };
                        plan.execute(&[value], &access, control, eval, |mut rows| rows.read_into(&mut batch))?;
                    }
                }
                if batch.is_empty() { break; }
                self.casts.validate_live(&access)?;
                let rows = batch.take_rows();
                let output = functions.output_columns(columns, &rows)?;
                count += rows.len();
                emit(&output, rows, crate::ObjectNames::new(Some(crate::session::Labels::Live(&access))))?;
            }
            Ok(count)
        })?;
        let changes = functions.changes();
        self.bindings = access.bindings.into_inner();
        session.finish_command(checks.into_inner());
        session.publish_read(changes, control)?;
        Ok(count)
    }
}
