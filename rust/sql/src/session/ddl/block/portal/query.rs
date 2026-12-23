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
use crate::session::{functions::Calls, ReadPlan, Session};
use executor::{plan::PhysicalPlan, ExecContext, Portal};
use std::cell::RefCell;
use values::ScalarValue;

pub(super) struct Query {
    plan: PhysicalPlan<BindingId, catalog::Oid>,
    parameters: Vec<ScalarValue>,
    bindings: Vec<Binding>,
    snapshot: engine::Snapshot,
    cursor: Portal<error::Error>,
}

impl Rows {
    pub(in crate::session::ddl::block) fn start(
        &mut self,
        portals: &Portals,
        plan: ReadPlan,
        parameters: Vec<ScalarValue>,
        access: Access<'_>,
        control: ExecContext<'_>,
    ) -> error::Result<()> {
        let bindings = access.bindings.into_inner();
        let bytes = size_of::<Query>()
            + super::row_bytes(&parameters)
            + bindings.capacity() * size_of::<Binding>();
        portals.charge(bytes, control)?;
        self.bytes += bytes;
        let plan = plan.into_physical();
        self.query = Some(Box::new(Query {
            cursor: Portal::new(&plan),
            plan,
            parameters,
            bindings,
            snapshot: access.snapshot,
        }));
        Ok(())
    }

    pub(in crate::session::ddl::block) fn resume(
        &mut self,
        session: &Session,
        owner: Option<&engine::Transaction>,
        pending: Option<&mut DeferredChecks>,
        run: super::super::exec::Run<'_>,
        motion: Motion,
        is_move: bool,
    ) -> error::Result<u64> {
        let control = run.control;
        let portals = &session.pl_portals;
        let Some(mut query) = self.query.take() else {
            return self.advance(portals, control, motion, is_move, || {
                Err(sql_error::invalid_row())
            });
        };
        let current = run.settings.snapshot();
        let settings = current.as_deref().unwrap_or(&session.settings);
        let access = Access {
            memory: &session.memory,
            parallel_worker: session.worker.is_some(),
            transitions: None,
            settings: Some((session.config.as_ref(), settings)),
            path: session.path_for(settings),
            bindings: RefCell::new(std::mem::take(&mut query.bindings)),
            instance: &session.instance,
            reads: None,
            owner,
            snapshot: query.snapshot.clone(),
        };
        let checks = RefCell::default();
        let mut calls = Calls::new(session, &access).with_settings(run.settings);
        if pending.is_some() {
            calls = calls.with_checks(&checks);
        }
        let n = calls.evaluate(|eval| {
            self.advance(portals, control, motion, is_move, || {
                query
                    .cursor
                    .next(&query.plan, &query.parameters, &access, control, eval)
            })
        })?;
        drop(calls);
        if let Some(pending) = pending {
            pending.append(checks.into_inner());
        }
        if !self.complete {
            query.bindings = access.bindings.into_inner();
            self.query = Some(query);
        }
        Ok(n)
    }
}
