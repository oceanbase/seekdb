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

use super::super::{query::Prepared, sql_context, IntoTarget};
use super::{Datum, Execution, Flow, Loop, Query, Statement};

use std::ops::ControlFlow;

impl Execution<'_> {
    pub(super) fn for_query(
        &mut self,
        spec: &Loop,
        stmt: &Statement,
        target: &IntoTarget,
        query: &Query,
    ) -> error::Result<Flow> {
        let control = self.host;
        let label = spec.kind.label();

        let Prepared {
            source,
            plan,
        } = self
            .prepare_cursor_query(query, stmt.scope, false)
            .map_err(|error| self.context(error, stmt, label))?;
        let resolver = self.host.types();
        let layouts = sql_spi::RecordLayouts::capture(
            plan.columns().iter().map(|c| &c.1),
            |oid| resolver.function_type(oid),
            |oid| resolver.composite_slots(oid),
        )?;
        let read_row = |values| Datum::cursor_row(resolver, plan.columns(), values, &layouts);
        let mut found = false;
        let mut outcome = Ok(ControlFlow::Continue(()));
        plan.stream(sql_spi::StreamMode::Reentrant, &mut |values| {
            control.check()?;
            found = true;
            outcome = read_row(Some(values))
                .and_then(|row| self.assign_row(target, row, true))
                .map_err(|error| self.context(error, stmt, label))
                .and_then(|()| self.iteration(spec));
            Ok(matches!(outcome, Ok(ControlFlow::Continue(()))))
        })
        .map_err(|e| self.context(sql_context(self.host, e, &source, true), stmt, label))?;
        let flow = outcome?.break_value().unwrap_or(Flow::Next);
        if !found {
            read_row(None)
                .and_then(|row| self.assign_row(target, row, false))
                .map_err(|error| self.context(error, stmt, label))?;
        }
        self.frame.set_found(found);
        Ok(flow)
    }
}
