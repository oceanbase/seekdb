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
pub(crate) enum Task {
    Empty,
    Normal,
    AddOnline,
    AddInstant,
    CompoundInstant,
    AddOffline,
    Drop,
    ColumnRedefinition,
    TableRedefinition,
    Modify,
    ModifyAutoincrement,
    Other,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Operation {
    Add,
    Drop,
    Change,
    Modify,
    Alter,
    Unknown,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum AddTask {
    Online,
    Instant,
    Offline,
    Redefinition,
}

pub(crate) struct AddColumn {
    pub instant: bool,
    pub autoincrement: bool,
    pub primary_key: bool,
    pub not_null_constraint: bool,
    pub stored_generated: bool,
    pub exists: bool,
    pub action_count: usize,
}

pub(crate) struct AddPeer {
    pub operation: Operation,
    pub same_name: bool,
}

pub(crate) trait AddCatalog {
    type Error;

    fn peer(&self, slot: usize) -> Result<AddPeer, Self::Error>;
    fn changes_order(&mut self) -> Result<bool, Self::Error>;
}

pub(crate) fn classify_add<C: AddCatalog>(
    catalog: &mut C,
    column: &AddColumn,
) -> Result<AddTask, C::Error> {
    if column.autoincrement || column.primary_key || column.not_null_constraint {
        return Ok(AddTask::Redefinition);
    }

    if column.exists {
        let mut replaces = false;
        for slot in 0..column.action_count {
            let peer = catalog.peer(slot)?;
            replaces |= peer.operation == Operation::Drop && peer.same_name;
        }
        if replaces {
            return Ok(AddTask::Redefinition);
        }
    }

    if column.stored_generated {
        Ok(AddTask::Offline)
    } else if !catalog.changes_order()? {
        Ok(AddTask::Online)
    } else if column.instant {
        Ok(AddTask::Instant)
    } else {
        Ok(AddTask::Offline)
    }
}

pub(crate) trait PreflightCatalog {
    type Error;

    fn action(&self, slot: usize) -> Result<Operation, Self::Error>;
    fn add_task(&self, slot: usize) -> Result<AddTask, Self::Error>;
    fn dropped_column(&self, slot: usize) -> Option<bool>;
    fn drop_instant_enabled(&self) -> bool;
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum PreflightError<E> {
    Catalog(E),
    UnknownOperation,
    MissingDrop(usize),
}

pub(crate) fn preflight_add<C: PreflightCatalog>(
    catalog: &C,
    count: usize,
) -> Result<Task, PreflightError<C::Error>> {
    let mut instant = false;
    let mut incompatible = false;
    for slot in 0..count {
        match catalog.action(slot).map_err(PreflightError::Catalog)? {
            Operation::Add if !instant => {
                instant =
                    catalog.add_task(slot).map_err(PreflightError::Catalog)? == AddTask::Instant;
            }
            Operation::Add | Operation::Modify => {}
            Operation::Drop | Operation::Change | Operation::Alter => incompatible = true,
            Operation::Unknown => return Err(PreflightError::UnknownOperation),
        }
        if instant && incompatible {
            return Ok(Task::TableRedefinition);
        }
    }
    Ok(Task::Empty)
}

pub(crate) fn preflight_drop<C: PreflightCatalog>(
    catalog: &C,
    count: usize,
    force_inplace: &mut bool,
) -> Result<(), PreflightError<C::Error>> {
    let mut instant = false;
    let mut other = false;
    for slot in 0..count {
        match catalog.action(slot).map_err(PreflightError::Catalog)? {
            Operation::Drop => {
                let autoincrement = catalog
                    .dropped_column(slot)
                    .ok_or(PreflightError::MissingDrop(slot))?;
                if catalog.drop_instant_enabled() {
                    if autoincrement {
                        *force_inplace = true;
                    } else {
                        instant = true;
                    }
                }
            }
            Operation::Add | Operation::Change | Operation::Modify | Operation::Alter => {
                other = true
            }
            Operation::Unknown => return Err(PreflightError::UnknownOperation),
        }
        if instant && other {
            *force_inplace = true;
            break;
        }
    }
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct State {
    pub task: Task,
    pub retry_at_executor: bool,
    pub lob_drops: u64,
}

pub(crate) struct DropColumn {
    pub exists: bool,
    pub heap_primary_key: bool,
    pub lob: bool,
}

pub(crate) struct ModifyColumn {
    pub offline: bool,
    pub primary_key: bool,
    pub has_rowkey: bool,
    pub has_primary_key: bool,
    pub add_autoincrement: bool,
    pub generated: bool,
    pub has_autoincrement: bool,
    pub heap_primary_key: bool,
    pub old_nullable: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Error {
    MissingDrop,
    DropHeapPrimaryKey,
    MissingRowkey,
    MultiplePrimaryKeys,
    GeneratedAutoincrement,
    HeapAutoincrement,
    MultipleAutoincrements,
}

impl State {
    pub(crate) fn add(&mut self, add: AddTask) {
        use AddTask as Add;
        use Task::*;

        self.task = match (add, self.task) {
            (Add::Redefinition, _) => TableRedefinition,
            (_, Drop | ColumnRedefinition) => ColumnRedefinition,
            (Add::Online, Empty | AddOnline) => AddOnline,
            (Add::Online, AddInstant | CompoundInstant | Normal | AddOffline) => self.task,
            (Add::Instant, Empty | AddOnline | AddInstant) => AddInstant,
            (Add::Instant, Normal | CompoundInstant) => CompoundInstant,
            (Add::Instant, AddOffline) => AddOffline,
            (Add::Offline, Empty | AddOnline | AddOffline) => AddOffline,
            _ => TableRedefinition,
        };
    }

    pub(crate) fn drop(&mut self, column: DropColumn) -> Result<(), Error> {
        if !column.exists {
            return Err(Error::MissingDrop);
        }
        if column.heap_primary_key {
            return Err(Error::DropHeapPrimaryKey);
        }
        self.lob_drops += u64::from(column.lob);
        self.task = match self.task {
            Task::Empty | Task::Drop => Task::Drop,
            Task::AddOnline | Task::AddOffline | Task::ColumnRedefinition => {
                Task::ColumnRedefinition
            }
            _ => Task::TableRedefinition,
        };
        Ok(())
    }

    pub(crate) fn modify(
        &mut self,
        operation: Operation,
        column: ModifyColumn,
    ) -> Result<(), Error> {
        if column.offline {
            if column.primary_key {
                if !column.has_rowkey {
                    return Err(Error::MissingRowkey);
                }
                if column.has_primary_key {
                    return Err(Error::MultiplePrimaryKeys);
                }
                self.task = Task::TableRedefinition;
            } else {
                self.merge_modify();
            }
        } else if column.add_autoincrement {
            if column.generated {
                return Err(Error::GeneratedAutoincrement);
            }
            if column.has_autoincrement {
                return Err(Error::MultipleAutoincrements);
            }
            if column.heap_primary_key {
                return Err(Error::HeapAutoincrement);
            }

            if column.old_nullable {
                self.merge_modify();
                self.retry_at_executor = true;
            } else {
                self.task = match self.task {
                    Task::Empty => Task::ModifyAutoincrement,
                    Task::Modify => Task::Modify,
                    _ => Task::TableRedefinition,
                };
            }
        } else {
            self.metadata_only(operation);
        }
        Ok(())
    }

    pub(crate) fn metadata_only(&mut self, operation: Operation) {
        self.task = match self.task {
            Task::Empty | Task::AddOnline | Task::Normal => Task::Normal,
            Task::AddInstant | Task::CompoundInstant if operation == Operation::Modify => {
                Task::CompoundInstant
            }
            _ => Task::TableRedefinition,
        };
    }

    fn merge_modify(&mut self) {
        self.task = match self.task {
            Task::Empty | Task::Modify => Task::Modify,
            _ => Task::TableRedefinition,
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct AddPeers {
        peers: [Result<AddPeer, &'static str>; 2],
        moved: bool,
    }

    impl AddCatalog for AddPeers {
        type Error = &'static str;

        fn peer(&self, slot: usize) -> Result<AddPeer, Self::Error> {
            self.peers[slot]
                .as_ref()
                .map(|peer| AddPeer {
                    operation: peer.operation,
                    same_name: peer.same_name,
                })
                .map_err(|code| *code)
        }

        fn changes_order(&mut self) -> Result<bool, Self::Error> {
            Ok(self.moved)
        }
    }

    #[test]
    fn add_scan_validates_later_actions_even_after_a_matching_drop() {
        let mut catalog = AddPeers {
            peers: [
                Ok(AddPeer {
                    operation: Operation::Drop,
                    same_name: true,
                }),
                Err("missing action"),
            ],
            moved: true,
        };
        let mut add = AddColumn {
            instant: true,
            autoincrement: false,
            primary_key: false,
            not_null_constraint: false,
            stored_generated: false,
            exists: true,
            action_count: 2,
        };
        assert!(matches!(
            classify_add(&mut catalog, &add),
            Err("missing action")
        ));

        add.exists = false;
        assert!(matches!(
            classify_add(&mut catalog, &add),
            Ok(AddTask::Instant)
        ));
        add.stored_generated = true;
        assert!(matches!(
            classify_add(&mut catalog, &add),
            Ok(AddTask::Offline)
        ));
        add.primary_key = true;
        assert!(matches!(
            classify_add(&mut catalog, &add),
            Ok(AddTask::Redefinition)
        ));
    }

    struct Actions<'a>(&'a [Operation]);

    impl PreflightCatalog for Actions<'_> {
        type Error = ();

        fn action(&self, slot: usize) -> Result<Operation, Self::Error> {
            Ok(self.0[slot])
        }

        fn add_task(&self, _: usize) -> Result<AddTask, Self::Error> {
            Ok(AddTask::Instant)
        }

        fn dropped_column(&self, slot: usize) -> Option<bool> {
            match slot {
                0 => Some(true),
                1 => None,
                _ => Some(false),
            }
        }

        fn drop_instant_enabled(&self) -> bool {
            true
        }
    }

    #[test]
    fn preflight_forces_redefinition_only_for_incompatible_compound_instant_add() {
        assert_eq!(
            preflight_add(&Actions(&[Operation::Add, Operation::Modify]), 2),
            Ok(Task::Empty)
        );
        assert_eq!(
            preflight_add(
                &Actions(&[Operation::Change, Operation::Add, Operation::Unknown]),
                3
            ),
            Ok(Task::TableRedefinition)
        );
    }

    #[test]
    fn autoincrement_drop_keeps_inplace_effect_when_a_later_drop_is_missing() {
        let mut inplace = false;
        assert_eq!(
            preflight_drop(
                &Actions(&[Operation::Drop, Operation::Drop]),
                2,
                &mut inplace
            ),
            Err(PreflightError::MissingDrop(1))
        );
        assert!(inplace);
    }

    fn update() -> ModifyColumn {
        ModifyColumn {
            offline: false,
            primary_key: false,
            has_rowkey: true,
            has_primary_key: true,
            add_autoincrement: false,
            generated: false,
            has_autoincrement: false,
            heap_primary_key: false,
            old_nullable: false,
        }
    }

    #[test]
    fn combines_online_modify_and_instant_add_in_both_orders() {
        let mut state = State {
            task: Task::Empty,
            retry_at_executor: false,
            lob_drops: 0,
        };
        state.add(AddTask::Instant);
        assert_eq!(state.modify(Operation::Modify, update()), Ok(()));
        assert_eq!(state.task, Task::CompoundInstant);

        state.task = Task::Empty;
        assert_eq!(state.modify(Operation::Modify, update()), Ok(()));
        state.add(AddTask::Instant);
        assert_eq!(state.task, Task::CompoundInstant);

        state.task = Task::AddInstant;
        assert_eq!(state.modify(Operation::Change, update()), Ok(()));
        assert_eq!(state.task, Task::TableRedefinition);
    }

    #[test]
    fn nullable_autoincrement_retry_survives_later_task_promotion() {
        let mut state = State {
            task: Task::Empty,
            retry_at_executor: false,
            lob_drops: 0,
        };
        let mut column = update();
        column.add_autoincrement = true;
        column.old_nullable = true;
        assert_eq!(state.modify(Operation::Modify, column), Ok(()));
        assert_eq!(state.task, Task::Modify);
        assert!(state.retry_at_executor);

        assert_eq!(
            state.drop(DropColumn {
                exists: true,
                heap_primary_key: false,
                lob: true
            }),
            Ok(())
        );
        assert_eq!(state.task, Task::TableRedefinition);
        assert!(state.retry_at_executor);
        assert_eq!(state.lob_drops, 1);
    }
}
