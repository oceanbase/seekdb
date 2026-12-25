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
        ExecControl::check(self).map_err(FunctionError::Interrupted)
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
    pub fn probe_cancelled(&self, now: Instant) -> bool {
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

    #[inline]
    fn check_signals(&self) -> Result<(), ExecutionInterruption> {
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
        Ok(())
    }

    pub fn check(&self) -> Result<(), ExecutionInterruption> {
        self.check_signals()?;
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

/// One local execution may share a polling interval across short operations.
/// Use only with a periodic frontend probe, never a worker stop condition.
/// Cancellation flags and active deadlines are checked on every call.
#[derive(Default)]
pub struct InterruptPoll(std::cell::Cell<usize>);

impl InterruptPoll {
    #[inline]
    pub fn check(&self, control: &ExecControl<'_>) -> Result<(), ExecutionInterruption> {
        let tick = self.0.get();
        self.0.set(tick.wrapping_add(1));
        if control.deadline.is_some() || tick.is_multiple_of(crate::EvalContext::CHECK_INTERVAL) {
            control.check()
        } else {
            control.check_signals()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ExecutionInterruption::{Cancelled, Disconnected, TimedOut, TransactionTimedOut};

    #[test]
    fn short_operations_observe_signals_and_deadlines_between_frontend_polls() {
        let poll = InterruptPoll::default();
        let disconnected = AtomicBool::new(false);
        let mut control = ExecControl::default().with_disconnect(Some(&disconnected));
        let cancelled = AtomicBool::new(false);
        control.cancelled = Some(&cancelled);
        assert_eq!(poll.check(&control), Ok(()));
        cancelled.store(true, Ordering::Release);
        assert_eq!(poll.check(&control), Err(Cancelled));
        disconnected.store(true, Ordering::Release);
        assert_eq!(poll.check(&control), Err(Disconnected));
        for (transaction, reason) in [(false, TimedOut), (true, TransactionTimedOut)] {
            let timed = ExecControl::new(Instant::now(), transaction, None);
            assert_eq!(poll.check(&timed), Err(reason));
        }
    }

    #[test]
    fn short_operations_cannot_starve_a_periodic_frontend_probe() {
        let pending = AtomicBool::new(false);
        let probe = |_: Instant| pending.load(Ordering::Acquire);
        let control = ExecControl::default().with_cancellation_probe(&probe);
        let poll = InterruptPoll::default();
        assert_eq!(poll.check(&control), Ok(()));
        pending.store(true, Ordering::Release);
        assert!((0..crate::EvalContext::CHECK_INTERVAL).any(|_| poll.check(&control) == Err(Cancelled)));
        let nested = InterruptPoll::default();
        assert_eq!(nested.check(&control), Err(Cancelled));
    }
}
