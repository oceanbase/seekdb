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
pub(crate) enum Work {
    Metadata,
    SingleTable,
    DoubleTable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Task {
    Empty,
    Normal,
    AddOnline,
    AddInstant,
    AddOffline,
    CompoundInstant,
    Drop,
    DropInstant,
    ColumnRedefinition,
    ModifyAutoincrement,
    CreateIndex,
    CreateLocalPartitionedIndex,
    Redefinition,
    Modify,
    AddPrimary,
    DropPrimary,
    ReplacePrimary,
    PartitionBy,
    ConvertCharacter,
    ChangeColumnName,
    Other(Work),
}

impl Task {
    pub(crate) fn work(self) -> Work {
        match self {
            Self::AddOffline
            | Self::Drop
            | Self::ColumnRedefinition
            | Self::Redefinition
            | Self::Modify
            | Self::AddPrimary
            | Self::DropPrimary
            | Self::ReplacePrimary
            | Self::PartitionBy
            | Self::ConvertCharacter => Work::DoubleTable,
            Self::ModifyAutoincrement | Self::CreateIndex | Self::CreateLocalPartitionedIndex => {
                Work::SingleTable
            }
            Self::Other(work) => work,
            _ => Work::Metadata,
        }
    }
}

pub(crate) struct Request {
    pub column_task: Task,
    pub adds_foreign_key: bool,
    pub alters_foreign_key: bool,
    pub alters_options: bool,
    pub alters_indexes: bool,
    pub alters_constraints: bool,
    pub drops_and_adds_index: bool,
    pub instant: bool,
    pub force: bool,
    pub decreases_lob_threshold: bool,
    pub other_lob_options: bool,
    pub column_count: usize,
}

pub(crate) trait Catalog {
    type Error;

    fn has_lob(&self) -> Result<bool, Self::Error>;
    fn drop_instant_enabled(&self) -> bool;
    fn foreign_keys(&self, task: Task) -> Result<(), Self::Error>;
    fn has_unused_columns(&self) -> Result<bool, Self::Error>;
    fn building_index(&mut self) -> Result<bool, Self::Error>;
    fn drops_multivalue_companion(&self, slot: usize) -> Result<bool, Self::Error>;
    fn has_sparse_index(&mut self) -> Result<bool, Self::Error>;
    fn changes_domain_index(&self) -> Result<bool, Self::Error>;
    fn adding_constraint(&self) -> Result<bool, Self::Error>;
    fn drop_and_add_index_enabled(&self) -> bool;
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Error<E> {
    Catalog(E),
    LobConflict,
    InstantDisabled,
    ForceDisabled,
    OptionsConflict,
    ForeignKeyConflict,
    MultivalueCompanion,
    BuildingIndex,
    ChangingDomainIndex,
    SparseIndex,
    AddingConstraint,
    DropAndAddIndexDisabled,
}

pub(crate) fn route<C: Catalog>(
    catalog: &mut C,
    request: &Request,
    task: &mut Task,
) -> Result<(), Error<C::Error>> {
    if request.adds_foreign_key && *task == Task::Empty {
        *task = Task::Normal;
    }

    let mut rewrites_lob = false;
    if request.decreases_lob_threshold {
        if *task != Task::Empty || request.other_lob_options {
            return Err(Error::LobConflict);
        }
        if catalog.has_lob().map_err(Error::Catalog)? {
            *task = Task::Redefinition;
            rewrites_lob = true;
        }
    }

    if matches!(
        request.column_task,
        Task::AddInstant | Task::CompoundInstant
    ) && (request.column_task != *task || request.adds_foreign_key)
    {
        *task = Task::Redefinition;
    }
    if request.instant && *task == Task::Drop {
        *task = Task::DropInstant;
        if !catalog.drop_instant_enabled() {
            return Err(Error::InstantDisabled);
        }
        catalog.foreign_keys(*task).map_err(Error::Catalog)?;
    }
    if request.column_task == Task::Drop && *task != Task::DropInstant {
        *task = Task::Redefinition;
    }
    if request.force {
        if !catalog.drop_instant_enabled() {
            return Err(Error::ForceDisabled);
        }
        *task = if catalog.has_unused_columns().map_err(Error::Catalog)? {
            Task::Redefinition
        } else {
            Task::Normal
        };
    }

    let work = task.work();
    if work != Work::Metadata && !rewrites_lob {
        if request.alters_options {
            return Err(Error::OptionsConflict);
        }
        if request.alters_foreign_key {
            return Err(Error::ForeignKeyConflict);
        }
    }
    if work != Work::Metadata || request.alters_indexes || request.alters_constraints {
        catalog.foreign_keys(*task).map_err(Error::Catalog)?;
    }
    if work == Work::DoubleTable {
        check_concurrent_work(catalog, request.column_count)?;
    }
    if *task == Task::Normal
        && request.drops_and_adds_index
        && !catalog.drop_and_add_index_enabled()
    {
        return Err(Error::DropAndAddIndexDisabled);
    }
    Ok(())
}

fn check_concurrent_work<C: Catalog>(
    catalog: &mut C,
    columns: usize,
) -> Result<(), Error<C::Error>> {
    let building_index = catalog.building_index().map_err(Error::Catalog)?;
    for slot in 0..columns {
        if catalog
            .drops_multivalue_companion(slot)
            .map_err(Error::Catalog)?
        {
            return Err(Error::MultivalueCompanion);
        }
    }
    let sparse = catalog.has_sparse_index().map_err(Error::Catalog)?;
    let changing_domain = catalog.changes_domain_index().map_err(Error::Catalog)?;

    if building_index {
        Err(Error::BuildingIndex)
    } else if changing_domain {
        Err(Error::ChangingDomainIndex)
    } else if sparse {
        Err(Error::SparseIndex)
    } else if catalog.adding_constraint().map_err(Error::Catalog)? {
        Err(Error::AddingConstraint)
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[derive(Default)]
    struct TestCatalog {
        lob: bool,
        instant: bool,
        unused: bool,
        building: bool,
        companion: bool,
        sparse: bool,
        sparse_error: Option<&'static str>,
        changes_domain: bool,
        adding: bool,
        fk_check: Cell<Option<Task>>,
        reads_concurrent_work: bool,
    }

    impl Catalog for TestCatalog {
        type Error = &'static str;

        fn has_lob(&self) -> Result<bool, Self::Error> {
            Ok(self.lob)
        }

        fn drop_instant_enabled(&self) -> bool {
            self.instant
        }

        fn foreign_keys(&self, task: Task) -> Result<(), Self::Error> {
            self.fk_check.set(Some(task));
            Ok(())
        }

        fn has_unused_columns(&self) -> Result<bool, Self::Error> {
            Ok(self.unused)
        }

        fn building_index(&mut self) -> Result<bool, Self::Error> {
            self.reads_concurrent_work = true;
            Ok(self.building)
        }

        fn drops_multivalue_companion(&self, _slot: usize) -> Result<bool, Self::Error> {
            Ok(self.companion)
        }

        fn has_sparse_index(&mut self) -> Result<bool, Self::Error> {
            self.sparse_error.map_or(Ok(self.sparse), Err)
        }

        fn changes_domain_index(&self) -> Result<bool, Self::Error> {
            Ok(self.changes_domain)
        }

        fn adding_constraint(&self) -> Result<bool, Self::Error> {
            Ok(self.adding)
        }

        fn drop_and_add_index_enabled(&self) -> bool {
            false
        }
    }

    const ALTER: Request = Request {
        column_task: Task::Empty,
        adds_foreign_key: false,
        alters_foreign_key: false,
        alters_options: false,
        alters_indexes: false,
        alters_constraints: false,
        drops_and_adds_index: false,
        instant: false,
        force: false,
        decreases_lob_threshold: false,
        other_lob_options: false,
        column_count: 0,
    };

    #[test]
    fn lobs_and_options_precede_concurrent_catalog_checks() {
        let mut catalog = TestCatalog {
            lob: true,
            ..TestCatalog::default()
        };
        let mut task = Task::Other(Work::DoubleTable);
        let mut request = Request {
            alters_options: true,
            decreases_lob_threshold: true,
            ..ALTER
        };
        assert_eq!(
            route(&mut catalog, &request, &mut task),
            Err(Error::LobConflict)
        );
        request.decreases_lob_threshold = false;
        assert_eq!(
            route(&mut catalog, &request, &mut task),
            Err(Error::OptionsConflict)
        );
        assert_eq!(catalog.fk_check.get(), None);
        assert!(!catalog.reads_concurrent_work);

        task = Task::Empty;
        request.decreases_lob_threshold = true;
        assert_eq!(route(&mut catalog, &request, &mut task), Ok(()));
        assert_eq!(task, Task::Redefinition);
        assert_eq!(catalog.fk_check.get(), Some(Task::Redefinition));
    }

    #[test]
    fn instant_and_force_expose_the_same_task_on_rejection() {
        let mut catalog = TestCatalog::default();
        let mut task = Task::Drop;
        let mut request = Request {
            column_task: Task::Drop,
            instant: true,
            ..ALTER
        };
        assert_eq!(
            route(&mut catalog, &request, &mut task),
            Err(Error::InstantDisabled)
        );
        assert_eq!(task, Task::DropInstant);
        assert_eq!(catalog.fk_check.get(), None);

        task = Task::Drop;
        catalog.instant = true;
        assert_eq!(route(&mut catalog, &request, &mut task), Ok(()));
        assert_eq!(catalog.fk_check.get(), Some(Task::DropInstant));

        request.force = true;
        catalog.unused = true;
        task = Task::Empty;
        request.instant = false;
        request.column_task = Task::Empty;
        assert_eq!(route(&mut catalog, &request, &mut task), Ok(()));
        assert_eq!(task, Task::Redefinition);
    }

    #[test]
    fn concurrent_errors_follow_the_catalog_read_order() {
        let mut catalog = TestCatalog {
            building: true,
            companion: true,
            sparse: true,
            sparse_error: Some("catalog"),
            changes_domain: true,
            adding: true,
            ..TestCatalog::default()
        };
        let mut task = Task::Other(Work::DoubleTable);
        let request = Request {
            column_count: 1,
            ..ALTER
        };
        assert_eq!(
            route(&mut catalog, &request, &mut task),
            Err(Error::MultivalueCompanion)
        );
        catalog.companion = false;
        assert_eq!(
            route(&mut catalog, &request, &mut task),
            Err(Error::Catalog("catalog"))
        );
        catalog.sparse_error = None;
        assert_eq!(
            route(&mut catalog, &request, &mut task),
            Err(Error::BuildingIndex)
        );
        catalog.building = false;
        assert_eq!(
            route(&mut catalog, &request, &mut task),
            Err(Error::ChangingDomainIndex)
        );
        catalog.changes_domain = false;
        assert_eq!(
            route(&mut catalog, &request, &mut task),
            Err(Error::SparseIndex)
        );
        catalog.sparse = false;
        assert_eq!(
            route(&mut catalog, &request, &mut task),
            Err(Error::AddingConstraint)
        );
    }
}
