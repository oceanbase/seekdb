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
use super::{Datum, Execution, Flow, Loop, Query, Run, Statement};
use crate::session::{spi::Spi, output_batch_size};
use std::num::NonZeroUsize;
use std::ops::ControlFlow;

impl Execution<'_, '_> {
    pub(super) fn for_query(
        &mut self,
        spec: &Loop,
        stmt: &Statement,
        target: &IntoTarget,
        query: &Query,
        run: Run<'_>,
    ) -> error::Result<Flow> {
        let control = run.control;
        let label = spec.kind.label();
        let env = self.environment();
        let access = env.access()?;
        let Prepared {
            source,
            start,
            plan,
            parameters,
        } = self
            .prepare_cursor_query(&access, query, stmt.scope, run, None)
            .map_err(|error| self.context(error, stmt, label))?;
        let resolver = access.resolver()?;
        let read_row = |values| Datum::query_row(resolver, plan.columns(), values);
        let spi = Spi::new(self.session, &access, run, self.pending.is_some());
        let limit = output_batch_size(&plan, &access)?;
        let mut found = false;
        let mut outcome = Ok(ControlFlow::Continue(()));
        spi.query(&plan, &parameters, |mut batches| {
            let mut request = limit.min(NonZeroUsize::new(10).unwrap());
            while let Some(batch) = batches.next_batch(request)? {
                spi.publish(self.pending.as_deref_mut());
                for values in batch {
                    control.check()?;
                    found = true;
                    outcome = read_row(Some(values))
                        .and_then(|row| self.assign_row(target, row, true))
                        .map_err(|error| self.context(error, stmt, label))
                        .and_then(|()| self.iteration(spec, run));
                    if !matches!(outcome, Ok(ControlFlow::Continue(()))) {
                        return Ok(());
                    }
                }
                request = limit.min(NonZeroUsize::new(50).unwrap());
            }
            Ok(())
        })
            .map_err(|error| self.context(sql_context(error, &source, start), stmt, label))?;
        let flow = outcome?.break_value().unwrap_or(Flow::Next);
        spi.publish(self.pending.as_deref_mut());
        if !found {
            read_row(None)
                .and_then(|row| self.assign_row(target, row, false))
                .map_err(|error| self.context(error, stmt, label))?;
        }
        self.frame.set_found(found);
        Ok(flow)
    }
}
