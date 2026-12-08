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

use std::num::NonZeroI64;
use std::time::Duration;

const POLL_INTERVAL: Duration = Duration::from_millis(100);

#[derive(Clone, Copy)]
pub struct DdlTaskId(NonZeroI64);

impl DdlTaskId {
    pub fn new(id: i64) -> Option<Self> {
        NonZeroI64::new(id).filter(|id| id.get() > 0).map(Self)
    }

    pub fn get(self) -> i64 {
        self.0.get()
    }
}

#[derive(Clone, Copy)]
pub enum WaitPolicy {
    Observe,
    SchemaChange {
        cancel_on_interrupt: bool,
        retry_at_executor: bool,
    },
    RetryingChange,
    IndexDrop,
}

#[derive(Debug, PartialEq, Eq)]
pub enum UnknownStatus {
    Standby,
    ShuttingDown,
}

#[derive(Debug, PartialEq, Eq)]
pub enum WaitOutcome<C, E> {
    Pending,
    Completed { result: C, forward_diagnostic: bool },
    Retry,
    Interrupted(E),
    Unknown(UnknownStatus),
}

pub struct TaskCompletion<C> {
    pub result: C,
    pub retryable: bool,
}

/// Observe published state and request cancellation without taking ownership
/// of the job. The scheduler remains responsible for releasing job resources.
pub trait DdlTaskObserver {
    type Completion;
    type Interruption;

    fn observe(
        &mut self,
        task: DdlTaskId,
        policy: WaitPolicy,
    ) -> Option<TaskCompletion<Self::Completion>>;
    fn write_blocked(&mut self) -> bool;
    fn session_interruption(&mut self) -> Option<Self::Interruption>;
    fn cancel(&mut self) -> bool;
    fn shutting_down(&mut self) -> bool;
    fn wait_for_update(&mut self, interval: Duration);
}

pub fn wait_for_task<O: DdlTaskObserver>(
    task: DdlTaskId,
    policy: WaitPolicy,
    observer: &mut O,
) -> WaitOutcome<O::Completion, O::Interruption> {
    let cancel_on_interrupt = match policy {
        WaitPolicy::Observe | WaitPolicy::IndexDrop => false,
        WaitPolicy::SchemaChange {
            cancel_on_interrupt,
            ..
        } => cancel_on_interrupt,
        WaitPolicy::RetryingChange => true,
    };
    let retry_at_executor = matches!(
        policy,
        WaitPolicy::SchemaChange {
            retry_at_executor: true,
            ..
        }
    );
    loop {
        if let Some(completion) = observer.observe(task, policy) {
            return if retry_at_executor && completion.retryable {
                WaitOutcome::Retry
            } else {
                WaitOutcome::Completed {
                    result: completion.result,
                    forward_diagnostic: !retry_at_executor,
                }
            };
        }
        if matches!(policy, WaitPolicy::Observe) {
            return WaitOutcome::Pending;
        }
        if matches!(policy, WaitPolicy::RetryingChange | WaitPolicy::IndexDrop)
            && observer.write_blocked()
        {
            return WaitOutcome::Unknown(UnknownStatus::Standby);
        }
        if let Some(error) = observer.session_interruption() {
            if !cancel_on_interrupt || observer.cancel() {
                return WaitOutcome::Interrupted(error);
            }
        }
        if !matches!(policy, WaitPolicy::IndexDrop) && observer.shutting_down() {
            return WaitOutcome::Unknown(UnknownStatus::ShuttingDown);
        }
        observer.wait_for_update(POLL_INTERVAL);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    #[derive(Default)]
    struct Job {
        completions: VecDeque<Option<i32>>,
        interrupted: bool,
        read_only: bool,
        stopping: bool,
        cancel_accepts: bool,
        retryable: bool,
    }

    impl DdlTaskObserver for Job {
        type Completion = i32;
        type Interruption = &'static str;

        fn observe(&mut self, _: DdlTaskId, _: WaitPolicy) -> Option<TaskCompletion<i32>> {
            self.completions
                .pop_front()
                .flatten()
                .map(|result| TaskCompletion {
                    result,
                    retryable: self.retryable,
                })
        }

        fn write_blocked(&mut self) -> bool {
            self.read_only
        }

        fn session_interruption(&mut self) -> Option<&'static str> {
            self.interrupted.then_some("query interrupted")
        }

        fn cancel(&mut self) -> bool {
            self.cancel_accepts
        }

        fn shutting_down(&mut self) -> bool {
            self.stopping
        }

        fn wait_for_update(&mut self, _: Duration) {
            assert!(!self.completions.is_empty(), "unexpected retry");
        }
    }

    #[test]
    fn observes_existing_completion_even_during_shutdown() {
        let task = DdlTaskId::new(407).unwrap();
        let mut job = Job {
            completions: [Some(-73)].into(),
            interrupted: true,
            read_only: true,
            stopping: true,
            ..Job::default()
        };
        assert_eq!(
            wait_for_task(task, WaitPolicy::RetryingChange, &mut job),
            WaitOutcome::Completed {
                result: -73,
                forward_diagnostic: true
            }
        );
        assert_eq!(
            wait_for_task(task, WaitPolicy::Observe, &mut job),
            WaitOutcome::Pending
        );
    }

    #[test]
    fn index_drop_returns_on_interrupt_without_waiting_to_cancel() {
        let task = DdlTaskId::new(17).unwrap();
        let mut job = Job {
            completions: [None, Some(0)].into(),
            interrupted: true,
            ..Job::default()
        };
        assert_eq!(
            wait_for_task(task, WaitPolicy::IndexDrop, &mut job),
            WaitOutcome::Interrupted("query interrupted")
        );
        assert_eq!(job.completions.len(), 1);
    }

    #[test]
    fn keeps_waiting_when_cancellation_failed() {
        let task = DdlTaskId::new(14).unwrap();
        let mut job = Job {
            completions: [None, Some(0)].into(),
            interrupted: true,
            ..Job::default()
        };
        let policy = WaitPolicy::SchemaChange {
            cancel_on_interrupt: true,
            retry_at_executor: false,
        };
        assert_eq!(
            wait_for_task(task, policy, &mut job),
            WaitOutcome::Completed {
                result: 0,
                forward_diagnostic: true
            }
        );
    }

    #[test]
    fn retries_only_eligible_completion_and_does_not_forward_it() {
        let task = DdlTaskId::new(14).unwrap();
        let policy = WaitPolicy::SchemaChange {
            cancel_on_interrupt: true,
            retry_at_executor: true,
        };
        let mut job = Job {
            completions: [Some(-29), Some(-112)].into(),
            retryable: true,
            ..Job::default()
        };
        assert_eq!(wait_for_task(task, policy, &mut job), WaitOutcome::Retry);
        job.retryable = false;
        assert_eq!(
            wait_for_task(task, policy, &mut job),
            WaitOutcome::Completed {
                result: -112,
                forward_diagnostic: false
            }
        );
    }

    #[test]
    fn reports_interruption_without_claiming_job_finished() {
        let task = DdlTaskId::new(14).unwrap();
        let mut job = Job {
            interrupted: true,
            cancel_accepts: true,
            ..Job::default()
        };
        assert_eq!(
            wait_for_task(task, WaitPolicy::RetryingChange, &mut job),
            WaitOutcome::Interrupted("query interrupted")
        );
    }

    #[test]
    fn reports_uncertain_completion_when_it_cannot_wait() {
        let task = DdlTaskId::new(14).unwrap();
        let mut standby = Job {
            read_only: true,
            interrupted: true,
            ..Job::default()
        };
        assert_eq!(
            wait_for_task(task, WaitPolicy::RetryingChange, &mut standby),
            WaitOutcome::Unknown(UnknownStatus::Standby)
        );
        let mut stopping = Job {
            stopping: true,
            interrupted: true,
            ..Job::default()
        };
        assert_eq!(
            wait_for_task(task, WaitPolicy::RetryingChange, &mut stopping),
            WaitOutcome::Unknown(UnknownStatus::ShuttingDown)
        );
    }
}
