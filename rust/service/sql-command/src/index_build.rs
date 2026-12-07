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

use std::time::Duration;

pub struct CreatedIndex {
    pub id: Option<u64>,
    pub catalog_version: i64,
}

pub struct BuildSubmission {
    pub index: CreatedIndex,
    pub task_id: i64,
    pub retry_at_executor: bool,
}

pub enum BuildError<E> {
    Service(E),
    MissingIndex,
}

pub trait CreateIndexService {
    type Error;

    fn submit(&mut self) -> Result<BuildSubmission, Self::Error>;
    fn assign_catalog_identity(&mut self, index: CreatedIndex);
    fn wait_for_build(&mut self, task_id: i64, retry_at_executor: bool) -> Result<(), Self::Error>;
}

pub fn build_index<S: CreateIndexService>(
    service: &mut S,
    system_index: bool,
    if_not_exists: bool,
) -> Result<(), BuildError<S::Error>> {
    let submission = service.submit().map_err(BuildError::Service)?;
    if submission.task_id == 0 || system_index {
        return Ok(());
    }
    let has_index = submission.index.id.is_some();
    service.assign_catalog_identity(submission.index);
    if has_index {
        service
            .wait_for_build(submission.task_id, submission.retry_at_executor)
            .map_err(BuildError::Service)
    } else if if_not_exists {
        Ok(())
    } else {
        Err(BuildError::MissingIndex)
    }
}

pub struct IndexBuildInterruption<E> {
    pub error: E,
    pub drop_unfinished_index: bool,
}

pub trait AlterIndexObserver {
    type Error;

    fn interruption(&mut self) -> Option<IndexBuildInterruption<Self::Error>>;
    fn poll_completion(&mut self) -> Result<bool, Self::Error>;
    fn drop_unfinished_index(&mut self);
    fn wait_for_update(&mut self, interval: Duration);
}

pub fn wait_index_from_alter<O: AlterIndexObserver>(
    observer: &mut O,
    has_index: bool,
    if_not_exists: bool,
    can_drop_unfinished_index: bool,
) -> Result<(), BuildError<O::Error>> {
    if !has_index {
        return if if_not_exists {
            Ok(())
        } else {
            Err(BuildError::MissingIndex)
        };
    }
    loop {
        if let Some(interrupted) = observer.interruption() {
            if interrupted.drop_unfinished_index && can_drop_unfinished_index {
                observer.drop_unfinished_index();
            }
            return Err(BuildError::Service(interrupted.error));
        }
        if observer.poll_completion().map_err(BuildError::Service)? {
            return Ok(());
        }
        observer.wait_for_update(Duration::from_millis(100));
    }
}
