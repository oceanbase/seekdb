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

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PrivilegeOption {
    Grantable,
    Plain,
}

pub(crate) struct PrivilegeGroups {
    pub grantable: bool,
    pub plain: bool,
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) enum ViewPersistenceError<E> {
    Service(E),
    InvalidDefinition,
    InvalidSchemaVersion,
}

pub(crate) trait ViewPersistenceCatalog {
    type Error;

    fn trigger_count(&mut self) -> Result<usize, Self::Error>;
    fn remove_trigger(&mut self, slot: usize) -> Result<(), Self::Error>;
    fn dependent_count(&mut self) -> Result<usize, Self::Error>;
    fn invalidate_dependent(&mut self, slot: usize) -> Result<(), Self::Error>;
    fn old_privilege_count(&mut self) -> Result<usize, Self::Error>;
    fn remove_privilege(&mut self, slot: usize) -> Result<(), Self::Error>;
    fn remove_original(&mut self) -> Result<(), Self::Error>;

    fn create_view(&mut self) -> Result<(), Self::Error>;
    fn new_dependency_count(&mut self) -> Result<usize, Self::Error>;
    fn insert_dependency(&mut self, slot: usize) -> Result<(), Self::Error>;
    fn new_privilege_count(&mut self) -> Result<usize, Self::Error>;
    fn retarget_privilege(&mut self, slot: usize) -> PrivilegeGroups;
    fn restore_privilege(
        &mut self,
        slot: usize,
        option: PrivilegeOption,
    ) -> Result<(), Self::Error>;
    fn definition_has_errors(&mut self) -> Result<bool, Self::Error>;
    fn last_schema_version(&mut self) -> Result<i64, Self::Error>;
    fn record_original_version(&mut self, version: i64) -> Result<(), Self::Error>;
}

pub(crate) fn persist_view<C: ViewPersistenceCatalog>(
    catalog: &mut C,
    replacing: bool,
) -> Result<(), ViewPersistenceError<C::Error>> {
    use ViewPersistenceError::*;

    if replacing {
        for slot in 0..catalog.trigger_count().map_err(Service)? {
            catalog.remove_trigger(slot).map_err(Service)?;
        }
        for slot in 0..catalog.dependent_count().map_err(Service)? {
            catalog.invalidate_dependent(slot).map_err(Service)?;
        }
        for slot in 0..catalog.old_privilege_count().map_err(Service)? {
            catalog.remove_privilege(slot).map_err(Service)?;
        }
        catalog.remove_original().map_err(Service)?;
    }

    catalog.create_view().map_err(Service)?;
    for slot in 0..catalog.new_dependency_count().map_err(Service)? {
        catalog.insert_dependency(slot).map_err(Service)?;
    }
    for slot in 0..catalog.new_privilege_count().map_err(Service)? {
        let groups = catalog.retarget_privilege(slot);
        if groups.grantable {
            catalog
                .restore_privilege(slot, PrivilegeOption::Grantable)
                .map_err(Service)?;
        }
        if groups.plain {
            catalog
                .restore_privilege(slot, PrivilegeOption::Plain)
                .map_err(Service)?;
        }
    }
    if catalog.definition_has_errors().map_err(Service)? {
        return Err(InvalidDefinition);
    }
    let version = catalog.last_schema_version().map_err(Service)?;
    if version <= 0 {
        return Err(InvalidSchemaVersion);
    }
    catalog.record_original_version(version).map_err(Service)
}
#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    enum Operation {
        RemoveTrigger,
        InvalidateDependent,
        RemovePrivilege,
        RemoveOriginal,
        Create,
        InsertDependency,
        RetargetPrivilege,
        Restore(PrivilegeOption),
        RecordVersion(i64),
    }

    #[derive(Default)]
    struct Catalog {
        operations: Vec<Operation>,
        reject_create: bool,
    }

    impl ViewPersistenceCatalog for Catalog {
        type Error = &'static str;

        fn trigger_count(&mut self) -> Result<usize, Self::Error> {
            Ok(1)
        }
        fn remove_trigger(&mut self, _: usize) -> Result<(), Self::Error> {
            self.operations.push(Operation::RemoveTrigger);
            Ok(())
        }

        fn dependent_count(&mut self) -> Result<usize, Self::Error> {
            Ok(1)
        }
        fn invalidate_dependent(&mut self, _: usize) -> Result<(), Self::Error> {
            self.operations.push(Operation::InvalidateDependent);
            Ok(())
        }

        fn old_privilege_count(&mut self) -> Result<usize, Self::Error> {
            Ok(1)
        }
        fn remove_privilege(&mut self, _: usize) -> Result<(), Self::Error> {
            self.operations.push(Operation::RemovePrivilege);
            Ok(())
        }

        fn remove_original(&mut self) -> Result<(), Self::Error> {
            self.operations.push(Operation::RemoveOriginal);
            Ok(())
        }

        fn create_view(&mut self) -> Result<(), Self::Error> {
            self.operations.push(Operation::Create);
            if self.reject_create {
                Err("CREATE")
            } else {
                Ok(())
            }
        }

        fn new_dependency_count(&mut self) -> Result<usize, Self::Error> {
            Ok(1)
        }
        fn insert_dependency(&mut self, _: usize) -> Result<(), Self::Error> {
            self.operations.push(Operation::InsertDependency);
            Ok(())
        }

        fn new_privilege_count(&mut self) -> Result<usize, Self::Error> {
            Ok(1)
        }
        fn retarget_privilege(&mut self, _: usize) -> PrivilegeGroups {
            self.operations.push(Operation::RetargetPrivilege);
            PrivilegeGroups {
                grantable: true,
                plain: true,
            }
        }

        fn restore_privilege(
            &mut self,
            _: usize,
            option: PrivilegeOption,
        ) -> Result<(), Self::Error> {
            self.operations.push(Operation::Restore(option));
            Ok(())
        }

        fn definition_has_errors(&mut self) -> Result<bool, Self::Error> {
            Ok(false)
        }
        fn last_schema_version(&mut self) -> Result<i64, Self::Error> {
            Ok(55)
        }
        fn record_original_version(&mut self, version: i64) -> Result<(), Self::Error> {
            self.operations.push(Operation::RecordVersion(version));
            Ok(())
        }
    }

    #[test]
    fn failed_replacement_stops_before_publishing_dependencies_privileges_and_version() {
        use Operation::*;

        let mut catalog = Catalog {
            reject_create: true,
            ..Catalog::default()
        };
        assert_eq!(
            persist_view(&mut catalog, true),
            Err(ViewPersistenceError::Service("CREATE"))
        );
        let prefix = [
            RemoveTrigger,
            InvalidateDependent,
            RemovePrivilege,
            RemoveOriginal,
            Create,
        ];
        assert_eq!(catalog.operations, prefix);

        catalog.reject_create = false;
        catalog.operations.clear();
        assert_eq!(persist_view(&mut catalog, true), Ok(()));
        let tail = [
            InsertDependency,
            RetargetPrivilege,
            Restore(PrivilegeOption::Grantable),
            Restore(PrivilegeOption::Plain),
            RecordVersion(55),
        ];
        assert_eq!(catalog.operations, [prefix.as_slice(), &tail].concat());
    }
}
