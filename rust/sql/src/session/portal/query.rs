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
    execution: QueryExecution<BindingId, catalog::Oid, error::Error>,
    bindings: Vec<Binding>,
    snapshot: engine::Snapshot,
    casts: crate::session::record::RecordCasts,
    layouts: sql_spi::RecordLayouts,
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
        let layouts = crate::session::cursor::column_layouts(access.resolver()?, plan.columns())?;
        let bindings = access.bindings.into_inner();
        let bytes =
            size_of::<Query>() + super::row_bytes(&parameters) + bindings.capacity() * size_of::<Binding>();
        let id = self.open(name, source, plan.columns(), layouts.clone(), locator, scroll, pinned, control)?;
        // A failed OPEN must not reserve a name or leak the entry's charge.
        let result = self.with_rows(name, id, |rows| {
            self.charge(bytes, control)?;
            rows.bytes += bytes;
            rows.query = Some(Box::new(Query {
                execution: QueryExecution::start(plan.into_physical(), parameters, &access.memory.for_execution(control)),
                bindings,
                snapshot: access.snapshot,
                casts,
                layouts,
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
        let access = Access {
            memory: &session.memory,
            statement: None, prepared: Some(&session.statements),
            cursors: Some(crate::session::cursor::View { sql: &session.activity.cursors, procedural: &session.portals }),
            common: &[], transition_tables: &[],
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
        let spi = Spi::new(session, &access, run, pending.is_some()).with_output(&query.layouts);
        let n = spi.evaluate(|eval| {
            self.advance(portals, control, motion, is_move, || {
                query.execution.next(&access, control, eval)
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
