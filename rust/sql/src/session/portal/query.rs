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
    ReadPlan, Session,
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

pub(super) struct Query {
    guests: crate::session::functions::GuestInstances,
    execution: QueryExecution<BindingId, catalog::Oid, error::Error>,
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
        let bindings = access.bindings.into_inner();
        let bytes =
            size_of::<Query>() + super::row_bytes(&parameters) + bindings.capacity() * size_of::<Binding>();
        let cache = crate::session::batches::Batches::new(
            plan.root().output.as_ref().clone(), access.memory.for_execution(control),
        );
        let id = self.open(name, source, plan.columns(), cache, locator, scroll, pinned, control)?;
        // A failed OPEN must not reserve a name or leak the entry's charge.
        let result = self.with_rows(name, id, |rows| {
            self.charge(bytes, control)?;
            rows.bytes += bytes;
            rows.query = Some(Box::new(Query {
                guests: Default::default(),
                execution: QueryExecution::start(plan.into_physical(), parameters, &access.memory.for_execution(control)),
                bindings,
                snapshot: access.snapshot,
                casts,
            }));
            Ok(id)
        });
        if result.is_err() {
            self.close(name, true)?;
        }
        result
    }
}

impl Rows {
    pub(super) fn suspend(&self) {
        if let Some(query) = &self.query {
            query.execution.suspend();
        }
    }

    pub(in crate::session) fn resume(
        &mut self,
        session: &Session,
        owner: Option<&engine::Transaction>,
        pending: Option<&mut DeferredChecks>,
        run: Run<'_>,
        motion: Motion,
        is_move: bool,
    ) -> error::Result<u64> {
        self.command(session, owner, pending, run, motion, is_move, None)
    }

    pub(super) fn command(
        &mut self,
        session: &Session,
        owner: Option<&engine::Transaction>,
        pending: Option<&mut DeferredChecks>,
        run: Run<'_>,
        motion: Motion,
        is_move: bool,
        receive: Option<&mut super::Receive<'_>>,
    ) -> error::Result<u64> {
        let control = run.control;
        let cached = match motion {
            Motion::Absolute(n) if n < 0 => self.complete,
            Motion::Absolute(n) => n <= self.seen(),
            Motion::Relative(n) | Motion::Traverse(n) => self.position.saturating_add(n) <= self.seen(),
        };
        if self.complete || cached {
            return self.operate(control, motion, is_move, receive, &mut |_, _| Err(sql_error::invalid_row()));
        }
        // Taking the execution is destructive on error, even if validation
        // fails before the first pull or a later emit fails.
        self.failed = true;
        let mut query = self.query.take().ok_or_else(sql_error::invalid_row)?;
        let current = run.settings.borrow().clone();
        let settings = current.as_deref().unwrap_or(&session.settings);
        let access = Access {
            memory: &session.memory,
            statement: None, prepared: Some(&session.statements),
            cursors: Some(crate::session::cursor::View { sql: &session.activity.cursors, procedural: &session.portals }),
            common: &[], load_common: None, transition_tables: &[],
            transaction_micros: Some(session.transaction_timestamp),
            statement_settings: Some(run.settings),
            settings: Some((session.config.as_ref(), settings)),
            path: session.path_for(settings),
            bindings: RefCell::new(std::mem::take(&mut query.bindings)),
            instance: &session.instance,
            reads: None,
            owner,
            snapshot: query.snapshot.clone(),
        };
        query.casts.validate_live(&access)?;
        let spi = Spi::new(session, &access, run, pending.is_some());
        query.execution.begin_motion(receive.is_some());
        let result = spi.calls().resume(&mut query.guests, |eval| {
            self.operate(control, motion, is_move, receive, &mut |demand, batch| {
                if !query.execution.next(&access, control, eval, demand, batch)? {
                    return Ok(false);
                }
                query.execution.prepare_retention(control, batch)?;
                Ok(true)
            })
        });
        self.failed = result.is_err();
        let n = result?;
        spi.publish(pending);
        if !self.complete {
            query.bindings = access.bindings.into_inner();
            self.query = Some(query);
        }
        Ok(n)
    }
}
