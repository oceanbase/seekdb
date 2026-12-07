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
pub(crate) enum ConstraintTask {
    CheckOrNotNull,
    ForeignKey,
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    Success,
    CheckViolation,
    NotNullViolation,
    OrphanedChild,
    EngineError,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ClientMessage {
    Success,
    CheckName,
    ForeignKeyName,
    EngineError,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ReportError<E> {
    NotInitialized,
    SqlProxyUnavailable,
    Write(E),
}

pub(crate) trait DiagnosticWriter {
    type Error;

    fn prepare(&mut self, task: ConstraintTask) -> Result<(), Self::Error>;
    fn write_admin(&mut self, success: bool) -> Result<(), Self::Error>;
    fn write_client(&mut self, message: ClientMessage) -> Result<(), Self::Error>;
    fn submit(&mut self) -> Result<(), Self::Error>;
}

pub(crate) fn report<W: DiagnosticWriter>(
    writer: &mut W, task: ConstraintTask, outcome: Outcome,
    initialized: bool, sql_proxy_available: bool,
) -> Result<(), ReportError<W::Error>> {
    use ReportError::{NotInitialized, SqlProxyUnavailable, Write};

    if !initialized {
        return Err(NotInitialized);
    }
    if task == ConstraintTask::Other {
        return Ok(());
    }
    if !sql_proxy_available {
        return Err(SqlProxyUnavailable);
    }

    let message = match (task, outcome) {
        (_, Outcome::Success) => ClientMessage::Success,
        (ConstraintTask::CheckOrNotNull, Outcome::CheckViolation | Outcome::NotNullViolation) => ClientMessage::CheckName,
        (ConstraintTask::ForeignKey, Outcome::OrphanedChild) => ClientMessage::ForeignKeyName,
        _ => ClientMessage::EngineError,
    };
    writer.prepare(task).map_err(Write)?;
    writer.write_admin(outcome == Outcome::Success).map_err(Write)?;
    writer.write_client(message).map_err(Write)?;
    writer.submit().map_err(Write)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum WriteStep {
        Prepare(ConstraintTask),
        Admin(bool),
        Client(ClientMessage),
        Submit,
    }

    #[derive(Default)]
    struct Writer {
        writes: Vec<WriteStep>,
        fail_at: Option<WriteStep>,
    }

    impl Writer {
        fn record(&mut self, step: WriteStep) -> Result<(), WriteStep> {
            self.writes.push(step);
            if self.fail_at == Some(step) { Err(step) } else { Ok(()) }
        }
    }

    impl DiagnosticWriter for Writer {
        type Error = WriteStep;

        fn prepare(&mut self, task: ConstraintTask) -> Result<(), WriteStep> {
            self.record(WriteStep::Prepare(task))
        }

        fn write_admin(&mut self, success: bool) -> Result<(), WriteStep> {
            self.record(WriteStep::Admin(success))
        }

        fn write_client(&mut self, message: ClientMessage) -> Result<(), WriteStep> {
            self.record(WriteStep::Client(message))
        }

        fn submit(&mut self) -> Result<(), WriteStep> {
            self.record(WriteStep::Submit)
        }
    }

    #[test]
    fn supplies_constraint_names_only_for_the_matching_task_and_outcome() {
        use ConstraintTask::{CheckOrNotNull, ForeignKey};
        use WriteStep::*;
        for (task, outcome, message) in [
            (CheckOrNotNull, Outcome::CheckViolation, ClientMessage::CheckName),
            (CheckOrNotNull, Outcome::NotNullViolation, ClientMessage::CheckName),
            (ForeignKey, Outcome::OrphanedChild, ClientMessage::ForeignKeyName),
            (ForeignKey, Outcome::CheckViolation, ClientMessage::EngineError),
            (CheckOrNotNull, Outcome::OrphanedChild, ClientMessage::EngineError),
            (CheckOrNotNull, Outcome::EngineError, ClientMessage::EngineError),
            (ForeignKey, Outcome::Success, ClientMessage::Success),
        ] {
            let mut writer = Writer::default();
            assert_eq!(report(&mut writer, task, outcome, true, true), Ok(()));
            assert_eq!(writer.writes, [Prepare(task), Admin(outcome == Outcome::Success), Client(message), Submit]);
        }
    }

    #[test]
    fn checks_admission_and_stops_after_each_writer_error() {
        use ReportError::*;
        use WriteStep::*;
        let mut writer = Writer::default();
        assert_eq!(report(&mut writer, ConstraintTask::Other, Outcome::Success, false, false), Err(NotInitialized));
        assert_eq!(report(&mut writer, ConstraintTask::Other, Outcome::Success, true, false), Ok(()));
        assert_eq!(report(&mut writer, ConstraintTask::ForeignKey, Outcome::Success, true, false), Err(SqlProxyUnavailable));
        assert!(writer.writes.is_empty());

        let task = ConstraintTask::ForeignKey;
        let steps = [Prepare(task), Admin(false), Client(ClientMessage::ForeignKeyName), Submit];
        for (index, step) in steps.into_iter().enumerate() {
            let mut writer = Writer { fail_at: Some(step), ..Writer::default() };
            assert_eq!(report(&mut writer, task, Outcome::OrphanedChild, true, true), Err(Write(step)));
            assert_eq!(writer.writes, steps[..=index]);
        }
    }
}
