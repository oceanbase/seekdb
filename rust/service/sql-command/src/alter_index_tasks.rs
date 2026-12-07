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

use crate::{
    alter_table_tasks::{Task, Work},
    primary_key::{self, ChangeAction, ColumnChange},
};

#[derive(Clone, Copy)]
pub(crate) enum Action {
    Add { fulltext_or_multivalue: bool },
    Drop,
    Rename,
    OtherIndex,
    Primary(ChangeAction),
    DropForeignKey,
}

pub(crate) struct HeapNameMatches {
    pub source: bool,
    pub destination: bool,
}

pub(crate) trait Catalog {
    type Error;

    fn action(&self, slot: usize) -> Result<Action, Self::Error>;
    fn drops_special_index(&mut self, slot: usize) -> Result<bool, Self::Error>;
    fn reuses_dropped_name(&self, drop_slot: usize, rename_slot: usize) -> bool;
    fn prepare_heap_names(&mut self, slot: usize) -> Result<usize, Self::Error>;
    fn heap_name_matches(
        &mut self,
        action_slot: usize,
        index_slot: usize,
    ) -> Result<HeapNameMatches, Self::Error>;
    fn column_change(&self, slot: usize) -> Result<ColumnChange, Self::Error>;
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Error<E> {
    Catalog(E),
    Allocation,
    ReusesSpecialName,
    TooManySpecialIndexes,
    HeapCatalog,
    RenameFromReserved,
    RenameToReserved,
    ReservedName,
    OfflineWithIndex,
    CompoundPrimary(Option<usize>),
    PrimaryOnHeap,
    MultiplePrimaryKeys,
}

pub(crate) struct State {
    pub task: Task,
    pub drops_and_adds: bool,
}

pub(crate) fn route<C: Catalog>(
    catalog: &mut C,
    state: &mut State,
    actions: usize,
    columns: usize,
    heap: bool,
) -> Result<(), (usize, Error<C::Error>)> {
    state.drops_and_adds = false;
    let mut dropping_special = Vec::new();
    let mut saw_drop = false;
    let mut saw_add = false;
    let mut saw_special_add = false;
    let mut previous = None;

    for slot in 0..actions {
        let action = catalog
            .action(slot)
            .map_err(|error| (slot, Error::Catalog(error)))?;
        match action {
            Action::Drop => {
                if catalog
                    .drops_special_index(slot)
                    .map_err(|error| (slot, Error::Catalog(error)))?
                {
                    dropping_special
                        .try_reserve(1)
                        .map_err(|_| (slot, Error::Allocation))?;
                    dropping_special.push(slot);
                }
            }
            Action::Rename
                if dropping_special
                    .iter()
                    .any(|&drop| catalog.reuses_dropped_name(drop, slot)) =>
            {
                return Err((slot, Error::ReusesSpecialName));
            }
            _ => {}
        }

        match action {
            Action::Primary(change) => {
                let changes = (0..columns).map(|column| catalog.column_change(column));
                state.task =
                    primary_key::route_task(change, state.task != Task::Empty, heap, changes)
                        .map_err(|error| {
                            let error = match error {
                                primary_key::TaskError::Catalog(error) => Error::Catalog(error),
                                primary_key::TaskError::Heap => Error::PrimaryOnHeap,
                                primary_key::TaskError::Compound => {
                                    Error::CompoundPrimary(previous)
                                }
                                primary_key::TaskError::MultiplePrimaryKeys => {
                                    Error::MultiplePrimaryKeys
                                }
                            };
                            (slot, error)
                        })
                        .map(|task| match task {
                            primary_key::Task::Add => Task::AddPrimary,
                            primary_key::Task::Drop => Task::DropPrimary,
                            primary_key::Task::Replace => Task::ReplacePrimary,
                            primary_key::Task::Redefine => Task::Redefinition,
                        })?;
            }
            Action::DropForeignKey if state.task == Task::Drop => {
                // The column drop handles its foreign keys.
                continue;
            }
            _ => {
                if heap && !matches!(action, Action::DropForeignKey) {
                    check_heap_names(catalog, slot, matches!(action, Action::Rename))
                        .map_err(|error| (slot, error))?;
                }
                if matches!(action, Action::Add { .. })
                    && matches!(
                        state.task,
                        Task::Modify
                            | Task::AddOnline
                            | Task::AddOffline
                            | Task::AddInstant
                            | Task::Redefinition
                    )
                {
                    state.task = Task::Redefinition;
                } else if state.task.work() != Work::Metadata {
                    return Err((slot, Error::OfflineWithIndex));
                } else {
                    state.task = Task::Normal;
                }
            }
        }
        previous = Some(slot);

        saw_drop |= matches!(action, Action::Drop);
        saw_add |= matches!(action, Action::Add { .. });
        state.drops_and_adds = saw_drop && saw_add;
        if matches!(
            action,
            Action::Add {
                fulltext_or_multivalue: true
            }
        ) {
            if saw_special_add {
                return Err((slot, Error::TooManySpecialIndexes));
            }
            saw_special_add = true;
        }
    }
    Ok(())
}

fn check_heap_names<C: Catalog>(
    catalog: &mut C,
    slot: usize,
    rename: bool,
) -> Result<(), Error<C::Error>> {
    // This path exposes unsupported for storage lookup failures as well as collisions.
    let count = catalog
        .prepare_heap_names(slot)
        .map_err(|_| Error::HeapCatalog)?;
    for index in 0..count {
        let names = catalog
            .heap_name_matches(slot, index)
            .map_err(|_| Error::HeapCatalog)?;
        if rename && names.source {
            return Err(Error::RenameFromReserved);
        }
        if names.destination {
            return Err(if rename {
                Error::RenameToReserved
            } else {
                Error::ReservedName
            });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestCatalog<'a> {
        actions: &'a [Action],
        special_drop: bool,
        reuses_name: bool,
        heap_matches: (bool, bool),
        column: ColumnChange,
    }

    impl<'a> TestCatalog<'a> {
        fn new(actions: &'a [Action]) -> Self {
            Self {
                actions,
                special_drop: false,
                reuses_name: false,
                heap_matches: (false, false),
                column: ColumnChange {
                    modify: true,
                    declares_primary_key: false,
                },
            }
        }
    }

    impl Catalog for TestCatalog<'_> {
        type Error = ();

        fn action(&self, slot: usize) -> Result<Action, ()> {
            Ok(self.actions[slot])
        }

        fn drops_special_index(&mut self, _slot: usize) -> Result<bool, ()> {
            Ok(self.special_drop)
        }

        fn reuses_dropped_name(&self, _drop: usize, _rename: usize) -> bool {
            self.reuses_name
        }

        fn prepare_heap_names(&mut self, _slot: usize) -> Result<usize, ()> {
            Ok(1)
        }

        fn heap_name_matches(
            &mut self,
            action: usize,
            _index: usize,
        ) -> Result<HeapNameMatches, ()> {
            let (source, destination) = if matches!(self.actions[action], Action::Rename) {
                self.heap_matches
            } else {
                (false, false)
            };
            Ok(HeapNameMatches {
                source,
                destination,
            })
        }

        fn column_change(&self, _slot: usize) -> Result<ColumnChange, ()> {
            Ok(ColumnChange {
                modify: self.column.modify,
                declares_primary_key: self.column.declares_primary_key,
            })
        }
    }

    fn classify(
        catalog: &mut TestCatalog<'_>,
        task: Task,
        heap: bool,
    ) -> (State, Result<(), (usize, Error<()>)>) {
        let mut state = State {
            task,
            drops_and_adds: false,
        };
        let actions = catalog.actions.len();
        let result = route(catalog, &mut state, actions, 1, heap);
        (state, result)
    }

    #[test]
    fn special_drop_reuse_precedes_heap_name_conflicts() {
        let mut catalog = TestCatalog::new(&[Action::Drop, Action::Rename]);
        catalog.special_drop = true;
        catalog.reuses_name = true;
        catalog.heap_matches = (true, true);
        let (state, result) = classify(&mut catalog, Task::Empty, true);
        assert_eq!(result, Err((1, Error::ReusesSpecialName)));
        assert_eq!(state.task, Task::Normal);

        catalog.special_drop = false;
        assert_eq!(
            classify(&mut catalog, Task::Empty, true).1,
            Err((1, Error::RenameFromReserved))
        );
        catalog.heap_matches.0 = false;
        assert_eq!(
            classify(&mut catalog, Task::Empty, true).1,
            Err((1, Error::RenameToReserved))
        );
    }

    #[test]
    fn folds_actions_before_enforcing_the_special_add_limit() {
        let special = Action::Add {
            fulltext_or_multivalue: true,
        };
        let actions = [Action::Drop, special, special];
        let mut catalog = TestCatalog::new(&actions);
        let (state, result) = classify(&mut catalog, Task::Empty, false);
        assert_eq!(state.task, Task::Normal);
        assert!(state.drops_and_adds);
        assert_eq!(result, Err((2, Error::TooManySpecialIndexes)));

        let actions = [special, Action::Rename];
        let mut catalog = TestCatalog::new(&actions);
        let (state, result) = classify(&mut catalog, Task::Modify, false);
        assert_eq!(state.task, Task::Redefinition);
        assert_eq!(result, Err((1, Error::OfflineWithIndex)));
    }

    #[test]
    fn uses_primary_key_policy_with_the_previous_successful_action() {
        let mut catalog =
            TestCatalog::new(&[Action::OtherIndex, Action::Primary(ChangeAction::Replace)]);
        assert_eq!(
            classify(&mut catalog, Task::Empty, false).1,
            Err((1, Error::CompoundPrimary(Some(0))))
        );

        let mut catalog = TestCatalog::new(&[Action::Primary(ChangeAction::Add)]);
        let (state, result) = classify(&mut catalog, Task::Modify, false);
        assert_eq!(result, Ok(()));
        assert_eq!(state.task, Task::Redefinition);
        catalog.column.declares_primary_key = true;
        assert_eq!(
            classify(&mut catalog, Task::Modify, false).1,
            Err((0, Error::MultiplePrimaryKeys))
        );
    }
}
