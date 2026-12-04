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

pub(crate) trait SchemaChange {
    type Error;

    fn check_ready(&mut self) -> Result<(), Self::Error>;
    fn initialize(&mut self) -> Result<(), Self::Error>;
    fn local_schema_version(&mut self) -> Result<i64, Self::Error>;
    fn begin(&mut self, schema_version: i64) -> Result<(), Self::Error>;
    fn check_schemas(&mut self) -> Result<(), Self::Error>;
    fn generate_schemas(&mut self) -> Result<(), Self::Error>;
    fn write_schemas(&mut self) -> Result<(), Self::Error>;
    fn transaction_started(&self) -> bool;
    fn before_commit(&mut self) -> Result<(), Self::Error>;
    fn end(&mut self, commit: bool) -> Result<(), Self::Error>;
    fn publish(&mut self) -> Result<(), Self::Error>;
    fn adjust_result(&mut self, result: Result<(), Self::Error>) -> Result<(), Self::Error>;
}

pub(crate) fn execute_schema_change<C: SchemaChange>(catalog: &mut C) -> Result<(), C::Error> {
    let mut result = (|| {
        catalog.check_ready()?;
        catalog.initialize()?;
        let schema_version = catalog.local_schema_version()?;
        catalog.begin(schema_version)?;
        catalog.check_schemas()?;
        catalog.generate_schemas()?;
        catalog.write_schemas()
    })();

    if catalog.transaction_started() {
        result = result.and_then(|()| catalog.before_commit());
        let end_result = catalog.end(result.is_ok());
        result = result.and(end_result);
    }
    result = result.and_then(|()| catalog.publish());
    catalog.adjust_result(result)
}
#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    enum Phase {
        CheckReady,
        Initialize,
        ReadVersion,
        Begin,
        CheckSchemas,
        Generation,
        Write,
        BeforeCommit,
        End(bool),
        Publish,
        Adjust,
    }

    #[derive(Default)]
    struct Change {
        started: bool,
        phases: Vec<Phase>,
        failures: Vec<Phase>,
    }

    impl Change {
        fn phase(&mut self, phase: Phase) -> Result<(), Phase> {
            self.phases.push(phase);
            if self.failures.contains(&phase) {
                Err(phase)
            } else {
                Ok(())
            }
        }
    }

    impl SchemaChange for Change {
        type Error = Phase;

        fn check_ready(&mut self) -> Result<(), Phase> {
            self.phase(Phase::CheckReady)
        }
        fn initialize(&mut self) -> Result<(), Phase> {
            self.phase(Phase::Initialize)
        }
        fn local_schema_version(&mut self) -> Result<i64, Phase> {
            self.phase(Phase::ReadVersion).map(|()| 42)
        }
        fn begin(&mut self, version: i64) -> Result<(), Phase> {
            assert_eq!(version, 42);
            self.phase(Phase::Begin)?;
            self.started = true;
            Ok(())
        }
        fn check_schemas(&mut self) -> Result<(), Phase> {
            self.phase(Phase::CheckSchemas)
        }
        fn generate_schemas(&mut self) -> Result<(), Phase> {
            self.phase(Phase::Generation)
        }
        fn write_schemas(&mut self) -> Result<(), Phase> {
            self.phase(Phase::Write)
        }
        fn transaction_started(&self) -> bool {
            self.started
        }
        fn before_commit(&mut self) -> Result<(), Phase> {
            self.phase(Phase::BeforeCommit)
        }
        fn end(&mut self, commit: bool) -> Result<(), Phase> {
            self.started = false;
            self.phase(Phase::End(commit))
        }
        fn publish(&mut self) -> Result<(), Phase> {
            self.phase(Phase::Publish)
        }
        fn adjust_result(&mut self, result: Result<(), Phase>) -> Result<(), Phase> {
            self.phase(Phase::Adjust)?;
            result
        }
    }

    #[test]
    fn rollback_retains_the_timeout_and_publication_requires_successful_commit() {
        use Phase::*;

        let prefix = [
            CheckReady,
            Initialize,
            ReadVersion,
            Begin,
            CheckSchemas,
            Generation,
            Write,
            BeforeCommit,
        ];
        for (failures, tail, result) in [
            (vec![], vec![End(true), Publish, Adjust], Ok(())),
            (
                vec![BeforeCommit, End(false)],
                vec![End(false), Adjust],
                Err(BeforeCommit),
            ),
            (vec![End(true)], vec![End(true), Adjust], Err(End(true))),
        ] {
            let mut change = Change {
                failures,
                ..Change::default()
            };
            assert_eq!(execute_schema_change(&mut change), result);
            assert_eq!(change.phases, [prefix.as_slice(), &tail].concat());
            assert!(!change.started);
        }

        let mut change = Change {
            failures: vec![Initialize],
            ..Change::default()
        };
        assert_eq!(execute_schema_change(&mut change), Err(Initialize));
        assert_eq!(change.phases, [CheckReady, Initialize, Adjust]);
    }
}
