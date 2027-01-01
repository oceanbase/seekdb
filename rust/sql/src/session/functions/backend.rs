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

use std::sync::Arc;
use std::time::{Duration, Instant};

use super::{Calls, Diagnostic, ScalarValue, SqlState};

// Bound how long a wait ignores the caller's own cancellation and deadlines.
const POLL_INTERVAL: Duration = Duration::from_millis(10);

impl Calls<'_> {
    pub(super) fn terminate_backend(&self, pid: &ScalarValue, timeout: Option<&ScalarValue>) -> error::Result<ScalarValue> {
        let pid = pid.as_i64().ok().flatten().ok_or_else(sql_error::invalid_row)? as i32;
        let timeout = timeout.and_then(|value| value.as_i64().ok().flatten()).unwrap_or(0);
        if timeout < 0 {
            return Err(Diagnostic::error(SqlState::NUMERIC_VALUE_OUT_OF_RANGE,
                "\"timeout\" must not be negative").into());
        }
        let instance = self.access.instance;
        let Some((owner, target)) = instance.backends.target(pid) else {
            return Ok(self.not_backend(pid));
        };
        // A committed REVOKE applies even inside a REPEATABLE READ transaction.
        let engine = instance.engine();
        let snapshot = match self.access.owner {
            Some(tx) => engine.catalog_snapshot(tx)?,
            None => engine.snapshot(None)?,
        };
        instance.catalog()?.resolver(&snapshot).check_terminate_backend(self.access.actor()?, owner)?;
        if !target.request() {
            return Ok(self.not_backend(pid));
        }
        if Arc::ptr_eq(&target, &self.session.termination) {
            return Err(Diagnostic::admin_shutdown().into());
        }
        if timeout == 0 {
            return Ok(ScalarValue::boolean(true));
        }
        if !self.wait_exit(&target, Duration::from_millis(timeout as u64))? {
            let unit = if timeout == 1 { "millisecond" } else { "milliseconds" };
            self.warn(format!("backend with PID {pid} did not terminate within {timeout} {unit}"));
            return Ok(ScalarValue::boolean(false));
        }
        Ok(ScalarValue::boolean(true))
    }

    fn wait_exit(&self, target: &crate::Termination, timeout: Duration) -> error::Result<bool> {
        let limit = Instant::now() + timeout;
        loop {
            self.check_caller()?;
            let remaining = limit.saturating_duration_since(Instant::now());
            let exited = target.wait_exit(remaining.min(POLL_INTERVAL));
            // On a tie, the caller's own cancellation or deadline wins.
            self.check_caller()?;
            if exited || Instant::now() >= limit {
                return Ok(exited);
            }
        }
    }

    fn check_caller(&self) -> error::Result<()> {
        use executor::ReadInterruption;
        if self.session.termination.requested() {
            return Err(Diagnostic::admin_shutdown().into());
        }
        if (self.session.disconnected)() {
            return Err(ReadInterruption::Cancelled.into());
        }
        let now = Instant::now();
        let tx = self.access.owner;
        if tx.and_then(|tx| tx.deadline()).is_some_and(|deadline| now >= deadline) {
            return Err(ReadInterruption::TransactionTimedOut.into());
        }
        if tx.and_then(|tx| tx.statement_deadline()).is_some_and(|deadline| now >= deadline) {
            return Err(ReadInterruption::TimedOut.into());
        }
        Ok(())
    }

    fn not_backend(&self, pid: i32) -> ScalarValue {
        self.warn(format!("PID {pid} is not a PostgreSQL backend process"));
        ScalarValue::boolean(false)
    }

    fn warn(&self, message: String) {
        self.session.notices.borrow_mut().push(sql_error::Notice::new("WARNING", SqlState::WARNING, message));
    }
}
