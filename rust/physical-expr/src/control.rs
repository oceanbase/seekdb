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

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use sql_function::{ExecutionControl, ExecutionInterruption, FunctionError};

impl ExecutionControl for ExecControl<'_> {
    fn memory_budget_bytes(&self) -> usize {
        self.memory_budget_bytes.unwrap_or(sql_function::DEFAULT_MEMORY_BUDGET_BYTES)
    }

    fn check(&self) -> Result<(), FunctionError> {
        (*self).check().map_err(FunctionError::Interrupted)
    }
}

/// The earliest deadline and the signals that can stop this execution.
#[derive(Clone, Copy, Default)]
pub struct ExecControl<'a> {
    memory_budget_bytes: Option<usize>,
    deadline: Option<(Instant, ExecutionInterruption)>,
    cancelled: Option<&'a AtomicBool>,
    disconnected: Option<&'a AtomicBool>,
    probe: Option<&'a (dyn Fn(Instant) -> bool + Sync)>,
}

impl<'a> ExecControl<'a> {
    pub fn new(
        deadline: Instant,
        transaction_deadline: bool,
        cancelled: Option<&'a AtomicBool>,
    ) -> Self {
        let reason = if transaction_deadline {
            ExecutionInterruption::TransactionTimedOut
        } else {
            ExecutionInterruption::TimedOut
        };
        Self {
            deadline: Some((deadline, reason)),
            cancelled,
            ..Self::default()
        }
    }

    pub fn with_memory_budget_bytes(self, bytes: usize) -> Self {
        Self {
            memory_budget_bytes: Some(bytes),
            ..self
        }
    }

    pub fn with_disconnect(self, disconnected: Option<&'a AtomicBool>) -> Self {
        Self {
            disconnected,
            ..self
        }
    }

    pub fn with_cancellation_probe(self, probe: &'a (dyn Fn(Instant) -> bool + Sync)) -> Self {
        Self {
            probe: Some(probe),
            ..self
        }
    }

    /// Allow a child execution to combine its own stop signal with the
    /// parent's cancellation probe without changing deadline semantics.
    pub fn probe_cancelled(self, now: Instant) -> bool {
        self.probe.is_some_and(|probe| probe(now))
    }

    pub fn deadline(self) -> Option<Instant> {
        self.deadline.map(|(deadline, _)| deadline)
    }

    pub(crate) fn sleep(self, duration: Duration) -> Result<(), ExecutionInterruption> {
        // Cancellation and disconnect flags do not wake the executing thread.
        const POLL: Duration = Duration::from_millis(10);
        let start = Instant::now();
        loop {
            self.check()?;
            let remaining = duration.saturating_sub(start.elapsed());
            if remaining.is_zero() {
                return Ok(());
            }
            let mut interval = remaining.min(POLL);
            if let Some(deadline) = self.deadline() {
                interval = interval.min(deadline.saturating_duration_since(Instant::now()));
            }
            std::thread::sleep(interval);
        }
    }

    pub fn check(self) -> Result<(), ExecutionInterruption> {
        if self
            .disconnected
            .is_some_and(|flag| flag.load(Ordering::Acquire))
        {
            return Err(ExecutionInterruption::Disconnected);
        }
        if self
            .cancelled
            .is_some_and(|flag| flag.load(Ordering::Acquire))
        {
            return Err(ExecutionInterruption::Cancelled);
        }
        if self.probe.is_some() || self.deadline.is_some() {
            let now = Instant::now();
            if self.probe_cancelled(now) {
                return Err(ExecutionInterruption::Cancelled);
            }
            if let Some((_, reason)) = self.deadline.filter(|(deadline, _)| now >= *deadline) {
                return Err(reason);
            }
        }
        Ok(())
    }
}
