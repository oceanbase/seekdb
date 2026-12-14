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
use std::time::Instant;

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
#[error("execution interrupted: {self:?}")]
pub enum ExecutionInterruption {
    Cancelled,
    Disconnected,
    TimedOut,
    TransactionTimedOut,
}

/// The earliest deadline and the signals that can stop this execution.
#[derive(Clone, Copy, Default)]
pub struct ExecControl<'a> {
    deadline: Option<(Instant, ExecutionInterruption)>,
    cancelled: Option<&'a AtomicBool>,
    disconnected: Option<&'a AtomicBool>,
}

impl<'a> ExecControl<'a> {
    pub fn new(deadline: Instant, transaction_deadline: bool, cancelled: Option<&'a AtomicBool>) -> Self {
        let reason = if transaction_deadline { ExecutionInterruption::TransactionTimedOut } else { ExecutionInterruption::TimedOut };
        Self { deadline: Some((deadline, reason)), cancelled, disconnected: None }
    }

    pub fn with_disconnect(self, disconnected: Option<&'a AtomicBool>) -> Self {
        Self { disconnected, ..self }
    }

    pub fn deadline(self) -> Option<Instant> {
        self.deadline.map(|(deadline, _)| deadline)
    }

    pub fn check(self) -> Result<(), ExecutionInterruption> {
        if self.disconnected.is_some_and(|flag| flag.load(Ordering::Acquire)) {
            Err(ExecutionInterruption::Disconnected)
        } else if self.cancelled.is_some_and(|flag| flag.load(Ordering::Acquire)) {
            Err(ExecutionInterruption::Cancelled)
        } else if let Some((_, reason)) = self.deadline.filter(|(deadline, _)| Instant::now() >= *deadline) {
            Err(reason)
        } else {
            Ok(())
        }
    }
}
