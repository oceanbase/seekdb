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

pub(crate) trait SchemaWriter {
    type Error;

    fn lock_dictionary(&mut self, slot: usize) -> Result<(), Self::Error>;
    fn stamp_version(&mut self, slot: usize) -> Result<(), Self::Error>;
    fn is_vector_delta(&self, slot: usize) -> bool;
    fn add_vector_jobs(&mut self, slot: usize) -> Result<(), Self::Error>;
    fn write_batch(&mut self) -> Result<(), Self::Error>;
}

pub(crate) fn persist_schemas<C: SchemaWriter>(
    catalog: &mut C,
    schemas: usize,
) -> Result<(), C::Error> {
    for slot in 0..schemas {
        catalog.lock_dictionary(slot)?;
        catalog.stamp_version(slot)?;
        if catalog.is_vector_delta(slot) {
            catalog.add_vector_jobs(slot)?;
        }
    }
    catalog.write_batch()
}

pub(crate) struct TabletFacts {
    pub has_tablet: bool,
    pub global_index: bool,
}

pub(crate) trait TabletWriter {
    type Error;

    fn tablet_facts(&self, slot: usize) -> TabletFacts;
    fn add_local(&mut self, slot: usize) -> Result<(), Self::Error>;
    fn queue_global(&mut self, slot: usize) -> Result<(), Self::Error>;
    fn add_origin_version(&mut self, slot: usize) -> Result<(), Self::Error>;
    fn write_origin_versions(&mut self) -> Result<(), Self::Error>;
    fn queue_local(&mut self) -> Result<(), Self::Error>;
    fn execute(&mut self) -> Result<(), Self::Error>;
}

pub(crate) fn persist_tablets<C: TabletWriter>(
    catalog: &mut C,
    schemas: usize,
) -> Result<(), C::Error> {
    let mut has_local = false;
    for slot in 0..schemas {
        let facts = catalog.tablet_facts(slot);
        if facts.has_tablet {
            if facts.global_index {
                catalog.queue_global(slot)?;
            } else {
                catalog.add_local(slot)?;
                has_local = true;
            }
        }
        catalog.add_origin_version(slot)?;
    }
    catalog.write_origin_versions()?;
    if has_local {
        catalog.queue_local()?;
        catalog.execute()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, Eq, PartialEq)]
    enum Effect {
        Lock(usize),
        Stamp(usize),
        Jobs(usize),
        WriteSchemas,
        Local(usize),
        Global(usize),
        Version(usize),
        WriteVersions,
        QueueLocal,
        Execute,
    }

    #[derive(Default)]
    struct Fixture {
        calls: Vec<Effect>,
        fail_jobs: bool,
        fail_versions: bool,
    }

    impl SchemaWriter for Fixture {
        type Error = &'static str;

        fn lock_dictionary(&mut self, slot: usize) -> Result<(), Self::Error> {
            self.calls.push(Effect::Lock(slot));
            Ok(())
        }

        fn stamp_version(&mut self, slot: usize) -> Result<(), Self::Error> {
            self.calls.push(Effect::Stamp(slot));
            Ok(())
        }

        fn is_vector_delta(&self, slot: usize) -> bool {
            slot == 1
        }

        fn add_vector_jobs(&mut self, slot: usize) -> Result<(), Self::Error> {
            self.calls.push(Effect::Jobs(slot));
            if self.fail_jobs {
                Err("jobs")
            } else {
                Ok(())
            }
        }

        fn write_batch(&mut self) -> Result<(), Self::Error> {
            self.calls.push(Effect::WriteSchemas);
            Ok(())
        }
    }

    impl TabletWriter for Fixture {
        type Error = &'static str;

        fn tablet_facts(&self, slot: usize) -> TabletFacts {
            TabletFacts {
                has_tablet: slot != 0,
                global_index: slot == 1,
            }
        }

        fn add_local(&mut self, slot: usize) -> Result<(), Self::Error> {
            self.calls.push(Effect::Local(slot));
            Ok(())
        }

        fn queue_global(&mut self, slot: usize) -> Result<(), Self::Error> {
            self.calls.push(Effect::Global(slot));
            Ok(())
        }

        fn add_origin_version(&mut self, slot: usize) -> Result<(), Self::Error> {
            self.calls.push(Effect::Version(slot));
            Ok(())
        }

        fn write_origin_versions(&mut self) -> Result<(), Self::Error> {
            self.calls.push(Effect::WriteVersions);
            if self.fail_versions {
                Err("versions")
            } else {
                Ok(())
            }
        }

        fn queue_local(&mut self) -> Result<(), Self::Error> {
            self.calls.push(Effect::QueueLocal);
            Ok(())
        }

        fn execute(&mut self) -> Result<(), Self::Error> {
            self.calls.push(Effect::Execute);
            Ok(())
        }
    }

    #[test]
    fn schema_batch_follows_dictionary_versions_and_vector_jobs() {
        use Effect::*;
        let mut fixture = Fixture::default();
        assert_eq!(persist_schemas(&mut fixture, 3), Ok(()));
        assert_eq!(
            fixture.calls,
            [
                Lock(0),
                Stamp(0),
                Lock(1),
                Stamp(1),
                Jobs(1),
                Lock(2),
                Stamp(2),
                WriteSchemas
            ]
        );
        let mut fixture = Fixture {
            fail_jobs: true,
            ..Fixture::default()
        };
        assert_eq!(persist_schemas(&mut fixture, 3), Err("jobs"));
        assert_eq!(
            fixture.calls,
            [Lock(0), Stamp(0), Lock(1), Stamp(1), Jobs(1)]
        );
    }

    #[test]
    fn root_tablets_write_all_versions_before_local_submission() {
        use Effect::*;
        let mut fixture = Fixture::default();
        assert_eq!(persist_tablets(&mut fixture, 3), Ok(()));
        assert_eq!(
            fixture.calls,
            [
                Version(0),
                Global(1),
                Version(1),
                Local(2),
                Version(2),
                WriteVersions,
                QueueLocal,
                Execute
            ]
        );
        let mut fixture = Fixture {
            fail_versions: true,
            ..Fixture::default()
        };
        assert_eq!(persist_tablets(&mut fixture, 3), Err("versions"));
        assert_eq!(
            fixture.calls,
            [
                Version(0),
                Global(1),
                Version(1),
                Local(2),
                Version(2),
                WriteVersions
            ]
        );
        let mut fixture = Fixture::default();
        assert_eq!(persist_tablets(&mut fixture, 2), Ok(()));
        assert_eq!(
            fixture.calls,
            [Version(0), Global(1), Version(1), WriteVersions]
        );
    }
}
