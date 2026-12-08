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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ValidationRequest {
    Check,
    NotNull,
    ForeignKey,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Transition {
    Publish,
    NotInitialized,
    NoSnapshot,
    Failed(i32),
}

pub(crate) struct RequestTiming {
    pub sent_at: i64,
    pub timeout: i64,
    pub now: i64,
}

pub(crate) trait ValidationTask {
    fn reply(&self) -> Option<Result<(), i32>>;
    fn record_result(&mut self, result: Result<(), i32>);
    fn may_retry(&mut self, code: i32) -> bool;
    fn reset_for_retry(&mut self);
    fn request_timing(&self) -> RequestTiming;
    fn clear_request_time(&mut self);
    fn submit(&mut self, request: ValidationRequest) -> Result<(), i32>;
    fn after_submit(&mut self);
    fn transition(&mut self, transition: Transition) -> Result<(), i32>;
}

pub(crate) fn advance<T: ValidationTask>(
    task: &mut T, request: Option<ValidationRequest>, initialized: bool, snapshot_version: i64,
) -> Result<(), i32> {
    if !initialized {
        return task.transition(Transition::NotInitialized);
    }
    if snapshot_version <= 0 {
        return task.transition(Transition::NoSnapshot);
    }
    if let Some(result) = task.reply() {
        task.record_result(result);
        match result {
            Ok(()) => return task.transition(Transition::Publish),
            Err(code) if !task.may_retry(code) => return task.transition(Transition::Failed(code)),
            Err(_) => task.reset_for_retry(),
        }
    }

    let timing = task.request_timing();
    let expired = timing.sent_at.saturating_add(timing.timeout) < timing.now;
    if expired {
        task.clear_request_time();
    }
    if timing.sent_at == 0 || expired {
        let result = request.map_or(Ok(()), |request| task.submit(request));
        task.after_submit();
        task.record_result(result);
        if let Err(code) = result {
            return task.transition(Transition::Failed(code));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, PartialEq, Eq)]
    enum Event {
        Record(Result<(), i32>),
        Retry(i32),
        Reset,
        Clear,
        Submit(ValidationRequest),
        Sync,
        Persist(Transition),
    }

    #[derive(Default)]
    struct Task {
        reply: Option<Result<(), i32>>,
        retryable: bool,
        sent_at: i64,
        now: i64,
        submit_error: Option<i32>,
        persist_error: Option<i32>,
        events: Vec<Event>,
    }

    impl ValidationTask for Task {
        fn reply(&self) -> Option<Result<(), i32>> {
            self.reply
        }

        fn record_result(&mut self, result: Result<(), i32>) {
            self.events.push(Event::Record(result));
        }

        fn may_retry(&mut self, code: i32) -> bool {
            self.events.push(Event::Retry(code));
            self.retryable
        }

        fn reset_for_retry(&mut self) {
            self.events.push(Event::Reset);
            self.reply = None;
            self.sent_at = 0;
        }

        fn request_timing(&self) -> RequestTiming {
            RequestTiming { sent_at: self.sent_at, timeout: 10, now: self.now }
        }

        fn clear_request_time(&mut self) {
            self.events.push(Event::Clear);
            self.sent_at = 0;
        }

        fn submit(&mut self, request: ValidationRequest) -> Result<(), i32> {
            self.events.push(Event::Submit(request));
            self.submit_error.map_or(Ok(()), Err)
        }

        fn after_submit(&mut self) {
            self.events.push(Event::Sync);
        }

        fn transition(&mut self, transition: Transition) -> Result<(), i32> {
            self.events.push(Event::Persist(transition));
            self.persist_error.map_or(Ok(()), Err)
        }
    }

    #[test]
    fn submits_only_when_no_request_is_outstanding_or_the_deadline_has_passed() {
        use Event::*;
        for request in [ValidationRequest::Check, ValidationRequest::NotNull, ValidationRequest::ForeignKey] {
            let mut task = Task { sent_at: 100, now: 110, ..Task::default() };
            assert_eq!(advance(&mut task, Some(request), true, 1), Ok(()));
            assert!(task.events.is_empty());

            task.now = 111;
            assert_eq!(advance(&mut task, Some(request), true, 1), Ok(()));
            assert_eq!(task.events, [Clear, Submit(request), Sync, Record(Ok(()))]);
        }
    }

    #[test]
    fn publishes_success_and_resubmits_only_retryable_failures() {
        use Event::*;
        let mut task = Task { reply: Some(Ok(())), ..Task::default() };
        let request = Some(ValidationRequest::ForeignKey);
        assert_eq!(advance(&mut task, request, true, 1), Ok(()));
        assert_eq!(task.events, [Record(Ok(())), Persist(Transition::Publish)]);

        task = Task { reply: Some(Err(-10)), ..Task::default() };
        assert_eq!(advance(&mut task, request, true, 1), Ok(()));
        assert_eq!(task.events, [Record(Err(-10)), Retry(-10), Persist(Transition::Failed(-10))]);

        task = Task { reply: Some(Err(-10)), retryable: true, sent_at: 100, now: 105, ..Task::default() };
        assert_eq!(advance(&mut task, request, true, 1), Ok(()));
        assert_eq!(
            task.events,
            [Record(Err(-10)), Retry(-10), Reset, Clear, Submit(ValidationRequest::ForeignKey),
             Sync, Record(Ok(()))],
        );
        assert_eq!(task.reply, None);
    }

    #[test]
    fn returns_the_status_write_result_for_admission_and_submit_failures() {
        use Event::*;
        let mut task = Task { persist_error: Some(-3), ..Task::default() };
        let request = Some(ValidationRequest::Check);
        assert_eq!(advance(&mut task, request, false, 1), Err(-3));
        assert_eq!(task.events, [Persist(Transition::NotInitialized)]);
        task.events.clear();
        assert_eq!(advance(&mut task, request, true, 0), Err(-3));
        assert_eq!(task.events, [Persist(Transition::NoSnapshot)]);

        task.events.clear();
        task.submit_error = Some(-2);
        assert_eq!(advance(&mut task, request, true, 1), Err(-3));
        assert_eq!(task.events, [Submit(ValidationRequest::Check), Sync, Record(Err(-2)), Persist(Transition::Failed(-2))]);

        let mut task = Task::default();
        assert_eq!(advance(&mut task, None, true, 1), Ok(()));
        assert_eq!(task.events, [Sync, Record(Ok(()))]);
    }
}
