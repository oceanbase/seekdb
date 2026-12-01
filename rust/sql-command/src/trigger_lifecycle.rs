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

pub struct TriggerVersions {
    pub table: i64,
    pub trigger: i64,
}

pub enum TriggerWriteError<E> {
    AlreadyExists(E),
    ConcurrentChange(E),
    Failed(E),
}

pub enum TriggerOutcome {
    Created,
    Existing,
}

pub trait TriggerCreationService {
    type Error;

    fn publish(&mut self) -> Result<TriggerVersions, TriggerWriteError<Self::Error>>;
    fn analyze_dependencies(&mut self) -> Result<(), TriggerWriteError<Self::Error>>;
    fn publish_dependencies(
        &mut self,
        versions: TriggerVersions,
    ) -> Result<(), TriggerWriteError<Self::Error>>;
}

pub fn create_trigger<S: TriggerCreationService>(
    service: &mut S,
    if_not_exists: bool,
) -> Result<TriggerOutcome, S::Error> {
    use TriggerWriteError::*;

    let result = (|| {
        let versions = service.publish()?;
        service.analyze_dependencies()?;
        match service.publish_dependencies(versions) {
            Err(ConcurrentChange(_)) => Ok(()),
            result => result,
        }
    })();

    match result {
        Ok(()) => Ok(TriggerOutcome::Created),
        Err(AlreadyExists(_)) if if_not_exists => Ok(TriggerOutcome::Existing),
        Err(AlreadyExists(error) | ConcurrentChange(error) | Failed(error)) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct ConcurrentTriggerChange {
        conflict_at_publish: bool,
        dependency_analysis_completed: bool,
        published_versions: Option<TriggerVersions>,
    }

    impl TriggerCreationService for ConcurrentTriggerChange {
        type Error = &'static str;

        fn publish(&mut self) -> Result<TriggerVersions, TriggerWriteError<Self::Error>> {
            if self.conflict_at_publish {
                return Err(TriggerWriteError::ConcurrentChange("initial publication"));
            }
            Ok(TriggerVersions {
                table: 42,
                trigger: 43,
            })
        }

        fn analyze_dependencies(&mut self) -> Result<(), TriggerWriteError<Self::Error>> {
            self.dependency_analysis_completed = true;
            Ok(())
        }

        fn publish_dependencies(
            &mut self,
            versions: TriggerVersions,
        ) -> Result<(), TriggerWriteError<Self::Error>> {
            self.published_versions = Some(versions);
            Err(TriggerWriteError::ConcurrentChange(
                "dependency publication",
            ))
        }
    }

    #[test]
    fn only_dependency_publication_tolerates_a_concurrent_change() {
        let mut trigger = ConcurrentTriggerChange {
            conflict_at_publish: true,
            dependency_analysis_completed: false,
            published_versions: None,
        };
        assert!(matches!(
            create_trigger(&mut trigger, false),
            Err("initial publication")
        ));
        assert!(!trigger.dependency_analysis_completed);
        assert!(trigger.published_versions.is_none());

        trigger.conflict_at_publish = false;
        assert!(matches!(
            create_trigger(&mut trigger, false),
            Ok(TriggerOutcome::Created)
        ));
        assert!(trigger.dependency_analysis_completed);
        assert!(matches!(
            trigger.published_versions,
            Some(TriggerVersions {
                table: 42,
                trigger: 43
            })
        ));
    }
}
