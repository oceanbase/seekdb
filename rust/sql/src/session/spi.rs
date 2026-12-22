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


//! SQL execution for callers nested in a session statement. The caller owns
//! its destination and decides when a batch's deferred checks become visible.
use super::{functions::{AttemptSettings, Calls}, ReadPlan, Session};
use crate::rows::{Access, DeferredChecks};
use executor::{ExecContext, QueryBatches};
use std::cell::RefCell;
use values::ScalarValue;

#[derive(Clone, Copy)]
pub(super) struct Run<'a> {
    pub control: ExecContext<'a>,
    pub settings: &'a AttemptSettings,
}

pub(super) struct Spi<'a> {
    session: &'a Session,
    access: &'a Access<'a>,
    run: Run<'a>,
    checks: Option<RefCell<DeferredChecks>>,
}

impl<'a> Spi<'a> {
    pub fn new(session: &'a Session, access: &'a Access<'a>, run: Run<'a>, writable: bool) -> Self {
        Self { session, access, run, checks: writable.then(Default::default) }
    }

    pub fn evaluate<T>(
        &self,
        consume: impl FnOnce(scalar::EvalContext<'_>) -> error::Result<T>,
    ) -> error::Result<T> {
        let mut calls = Calls::new(self.session, self.access).with_settings(self.run.settings);
        if let Some(checks) = &self.checks {
            calls = calls.with_checks(checks);
        }
        calls.evaluate(consume)
    }

    pub fn query(
        &self,
        plan: &ReadPlan,
        parameters: &[ScalarValue],
        consume: impl FnMut(QueryBatches<'_, error::Error>) -> error::Result<()>,
    ) -> error::Result<()> {
        self.evaluate(|eval| plan.execute(parameters, self.access, self.run.control, eval, consume))
    }

    pub fn publish(&self, pending: Option<&mut DeferredChecks>) {
        if let (Some(pending), Some(checks)) = (pending, &self.checks) {
            pending.append(checks.take());
        }
    }
}
