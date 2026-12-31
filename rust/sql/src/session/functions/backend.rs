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

use super::{Calls, Diagnostic, SqlState};
use crate::session::Notice;
use executor::ReadInterruption;
use std::sync::Arc;
use std::time::{Duration, Instant};

impl Calls<'_> {
    /// Sessions share a process. A backend PID only names an entry in the
    /// session registry and must never be used to signal the operating system.
    pub(super) fn terminate_backend(&self, pid: i32, timeout: i64) -> error::Result<bool> {
        let Ok(millis) = u64::try_from(timeout) else {
            return Err(Diagnostic::error(
                SqlState::NUMERIC_VALUE_OUT_OF_RANGE,
                "\"timeout\" must not be negative",
            )
            .into());
        };
        let target = self.access.instance.backends.target(pid);
        if let Some((owner, _)) = &target {
            self.access.resolver()?.check_terminate_backend(*owner)?;
        }
        let Some((_, target)) = target.filter(|(_, target)| target.request()) else {
            self.warn(format!("PID {pid} is not a PostgreSQL backend process"));
            return Ok(false);
        };
        if Arc::ptr_eq(&target, &self.session.termination) {
            return Err(Diagnostic::admin_shutdown().into());
        }
        if millis == 0 {
            return Ok(true);
        }
        // Bound the wait by this statement's own deadlines, and keep it open to
        // a cancellation or termination while the target rolls back.
        let tx = self
            .access
            .owner
            .ok_or(physical_expr::Error::MissingInput)?;
        let (start, limit) = (Instant::now(), Duration::from_millis(millis));
        let deadlines = [
            (tx.deadline(), ReadInterruption::TransactionTimedOut),
            (tx.statement_deadline(), ReadInterruption::TimedOut),
        ];
        let expired = deadlines
            .into_iter()
            .filter_map(|(at, reason)| Some((at?.saturating_duration_since(start), reason)))
            .filter(|(wait, _)| *wait < limit)
            .min_by_key(|(wait, _)| *wait);
        let wait = expired.as_ref().map_or(limit, |(wait, _)| *wait);
        if tx.wait_interruptible(wait, |time| target.wait_exit(time))? {
            return Ok(true);
        }
        if let Some((_, reason)) = expired {
            return Err(reason.into());
        }
        let unit = if millis == 1 {
            "millisecond"
        } else {
            "milliseconds"
        };
        self.warn(format!(
            "backend with PID {pid} did not terminate within {millis} {unit}"
        ));
        Ok(false)
    }

    fn warn(&self, message: String) {
        self.session
            .notices
            .borrow_mut()
            .push(Notice::new("WARNING", SqlState::WARNING, message));
    }
}
