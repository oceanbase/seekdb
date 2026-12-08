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

use crate::constraint_validation_task::ValidationRequest;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Stage {
    Wait,
    Validate,
    Publish,
    Failed,
    Succeeded,
    Unknown,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum TaskError<E> {
    NotInitialized,
    NoSchemaService,
    ServiceStopped,
    MissingSource,
    UnknownStage,
    Engine(E),
}

pub(crate) trait Lifecycle {
    type Error;

    fn schema_service_available(&self) -> bool;
    fn ddl_service_started(&self) -> bool;
    fn stop_retrying(&mut self);
    fn refresh_status(&mut self) -> Result<(), Self::Error>;
    fn refresh_schema_version(&mut self) -> Result<(), Self::Error>;
    fn source_table_exists(&mut self) -> Result<bool, Self::Error>;
    fn may_retry(&self, error: &TaskError<Self::Error>) -> bool;
    fn mark_failed(&mut self, error: &TaskError<Self::Error>);
    fn stage(&self) -> Stage;
    fn wait(&mut self) -> Result<(), Self::Error>;
    fn validate(&mut self) -> Result<(), Self::Error>;
    fn publication_kind(&self) -> Option<ValidationRequest>;
    fn publish(&mut self, kind: ValidationRequest) -> Result<(), Self::Error>;
    fn after_publication(&mut self);
    fn finish_publication(&mut self, outcome: Result<(), Self::Error>) -> Result<(), Self::Error>;
    fn fail(&mut self) -> Result<(), Self::Error>;
    fn succeed(&mut self) -> Result<(), Self::Error>;
}

pub(crate) fn advance<T: Lifecycle>(
    task: &mut T, initialized: bool,
) -> Result<(), TaskError<T::Error>> {
    use TaskError::*;

    if !initialized {
        return Err(NotInitialized);
    }
    if !task.schema_service_available() {
        return Err(NoSchemaService);
    }
    if !task.ddl_service_started() {
        task.stop_retrying();
        return Err(ServiceStopped);
    }
    task.refresh_status().map_err(Engine)?;
    task.refresh_schema_version().map_err(Engine)?;
    let catalog_error = match task.source_table_exists() {
        Ok(true) => None,
        Ok(false) => Some(MissingSource),
        Err(error) => Some(Engine(error)),
    };
    if let Some(error) = catalog_error.as_ref().filter(|error| !task.may_retry(error)) {
        task.mark_failed(error);
    }

    let stage = task.stage();
    if let Some(error) = catalog_error.filter(|_| !matches!(stage, Stage::Failed | Stage::Succeeded)) {
        return Err(error);
    }
    match stage {
        Stage::Wait => task.wait(),
        Stage::Validate => task.validate(),
        Stage::Publish => {
            let outcome = task.publication_kind().map_or(Ok(()), |kind| task.publish(kind));
            task.after_publication();
            task.finish_publication(outcome)
        }
        Stage::Failed => task.fail(),
        Stage::Succeeded => task.succeed(),
        Stage::Unknown => return Err(UnknownStage),
    }
    .map_err(Engine)
}

#[cfg(test)]
mod tests {
    use super::*;
    use TaskError::*;

    #[derive(Debug, PartialEq, Eq)]
    enum Step {
        StopRetrying,
        RefreshStatus,
        RefreshSchema,
        Source,
        MarkFailed,
        Run(Stage),
        Publish(ValidationRequest),
        AfterPublication,
        FinishPublication(Result<(), i32>),
    }

    struct Task {
        schema_available: bool,
        running: bool,
        phase: Stage,
        refreshed_phase: Option<Stage>,
        failed_phase: Option<Stage>,
        schema: Result<(), i32>,
        source: Result<bool, i32>,
        retry_catalog: bool,
        publication: Option<ValidationRequest>,
        publish_result: Result<(), i32>,
        finish_result: Result<(), i32>,
        steps: Vec<Step>,
    }

    impl Default for Task {
        fn default() -> Self {
            Self {
                schema_available: true,
                running: true,
                phase: Stage::Wait,
                refreshed_phase: None,
                failed_phase: None,
                schema: Ok(()),
                source: Ok(true),
                retry_catalog: false,
                publication: Some(ValidationRequest::Check),
                publish_result: Ok(()),
                finish_result: Ok(()),
                steps: Vec::new(),
            }
        }
    }

    impl Lifecycle for Task {
        type Error = i32;

        fn schema_service_available(&self) -> bool { self.schema_available }
        fn ddl_service_started(&self) -> bool { self.running }
        fn stop_retrying(&mut self) { self.steps.push(Step::StopRetrying); }

        fn refresh_status(&mut self) -> Result<(), i32> {
            self.steps.push(Step::RefreshStatus);
            if let Some(phase) = self.refreshed_phase {
                self.phase = phase;
            }
            Ok(())
        }

        fn refresh_schema_version(&mut self) -> Result<(), i32> {
            self.steps.push(Step::RefreshSchema);
            self.schema
        }

        fn source_table_exists(&mut self) -> Result<bool, i32> {
            self.steps.push(Step::Source);
            self.source
        }

        fn may_retry(&self, _error: &TaskError<i32>) -> bool { self.retry_catalog }

        fn mark_failed(&mut self, _error: &TaskError<i32>) {
            self.steps.push(Step::MarkFailed);
            if let Some(phase) = self.failed_phase {
                self.phase = phase;
            }
        }

        fn stage(&self) -> Stage { self.phase }

        fn wait(&mut self) -> Result<(), i32> {
            self.steps.push(Step::Run(Stage::Wait));
            Ok(())
        }

        fn validate(&mut self) -> Result<(), i32> {
            self.steps.push(Step::Run(Stage::Validate));
            Ok(())
        }

        fn publication_kind(&self) -> Option<ValidationRequest> { self.publication }

        fn publish(&mut self, kind: ValidationRequest) -> Result<(), i32> {
            self.steps.push(Step::Publish(kind));
            self.publish_result
        }

        fn after_publication(&mut self) { self.steps.push(Step::AfterPublication); }

        fn finish_publication(&mut self, outcome: Result<(), i32>) -> Result<(), i32> {
            self.steps.push(Step::FinishPublication(outcome));
            self.finish_result
        }

        fn fail(&mut self) -> Result<(), i32> {
            self.steps.push(Step::Run(Stage::Failed));
            Ok(())
        }

        fn succeed(&mut self) -> Result<(), i32> {
            self.steps.push(Step::Run(Stage::Succeeded));
            Ok(())
        }
    }

    #[test]
    fn uses_refreshed_status_after_catalog_admission() {
        use Step::*;
        let mut task = Task { refreshed_phase: Some(Stage::Validate), ..Task::default() };
        assert_eq!(advance(&mut task, true), Ok(()));
        assert_eq!(task.steps, [RefreshStatus, RefreshSchema, Source, Run(Stage::Validate)]);

        let mut task = Task { source: Ok(false), failed_phase: Some(Stage::Failed), ..Task::default() };
        assert_eq!(advance(&mut task, true), Ok(()));
        assert_eq!(task.steps, [RefreshStatus, RefreshSchema, Source, MarkFailed, Run(Stage::Failed)]);

        let mut task = Task { source: Ok(false), ..Task::default() };
        assert_eq!(advance(&mut task, true), Err(MissingSource));
        assert_eq!(task.steps, [RefreshStatus, RefreshSchema, Source, MarkFailed]);

        let mut task = Task { phase: Stage::Unknown, ..Task::default() };
        assert_eq!(advance(&mut task, true), Err(UnknownStage));
        assert_eq!(task.steps, [RefreshStatus, RefreshSchema, Source]);
    }

    #[test]
    fn only_catalog_errors_allow_terminal_cleanup() {
        use Step::*;
        let mut task = Task {
            source: Err(-7), phase: Stage::Succeeded, retry_catalog: true, ..Task::default()
        };
        assert_eq!(advance(&mut task, true), Ok(()));
        assert_eq!(task.steps, [RefreshStatus, RefreshSchema, Source, Run(Stage::Succeeded)]);

        let mut task = Task { source: Err(-7), retry_catalog: true, ..Task::default() };
        assert_eq!(advance(&mut task, true), Err(Engine(-7)));
        assert_eq!(task.steps, [RefreshStatus, RefreshSchema, Source]);

        let mut task = Task { schema: Err(-8), phase: Stage::Succeeded, ..Task::default() };
        assert_eq!(advance(&mut task, true), Err(Engine(-8)));
        assert_eq!(task.steps, [RefreshStatus, RefreshSchema]);

        let mut task = Task { running: false, ..Task::default() };
        assert_eq!(advance(&mut task, true), Err(ServiceStopped));
        assert_eq!(task.steps, [StopRetrying]);

        let mut task = Task { schema_available: false, running: false, ..Task::default() };
        assert_eq!(advance(&mut task, false), Err(NotInitialized));
        assert_eq!(advance(&mut task, true), Err(NoSchemaService));
        assert!(task.steps.is_empty());
    }

    #[test]
    fn forwards_publication_result_after_synchronizing() {
        use Step::*;
        let mut task = Task {
            phase: Stage::Publish, publication: Some(ValidationRequest::ForeignKey),
            publish_result: Err(-9), finish_result: Err(-10), ..Task::default()
        };
        assert_eq!(advance(&mut task, true), Err(Engine(-10)));
        assert_eq!(task.steps, [
            RefreshStatus, RefreshSchema, Source, Publish(ValidationRequest::ForeignKey),
            AfterPublication, FinishPublication(Err(-9)),
        ]);

        let mut task = Task { phase: Stage::Publish, publication: None, ..Task::default() };
        assert_eq!(advance(&mut task, true), Ok(()));
        assert_eq!(task.steps, [
            RefreshStatus, RefreshSchema, Source, AfterPublication, FinishPublication(Ok(())),
        ]);
    }
}
