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
    AlterPartition,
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

pub(crate) struct StoredAction {
    pub stored_generated: bool,
    pub operation: Operation,
}

pub(crate) trait PromotionCatalog {
    type Error;

    fn check_service(&self) -> Result<(), Self::Error>;
    fn load_indexes(&mut self) -> Result<usize, Self::Error>;
    fn load_dropped_columns(&mut self) -> Result<usize, Self::Error>;
    fn select_index(&mut self, slot: usize) -> Result<(), Self::Error>;
    fn index_contains_dropped_column(&self, slot: usize) -> Result<bool, Self::Error>;
    fn drop_instant_enabled(&self) -> bool;
    fn original_has_stored_column(&self, slot: usize) -> Result<bool, Self::Error>;
    fn stored_action(&self, slot: usize) -> Result<StoredAction, Self::Error>;
    fn modifies_partition_key(&self, slot: usize) -> Result<bool, Self::Error>;
    fn next_lob_column(&mut self) -> Result<Option<bool>, Self::Error>;
}

pub(crate) struct PromotionFacts {
    pub original_count: usize,
    pub action_count: usize,
    pub lob_drops: u64,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum PromotionError<E> {
    Catalog(E),
    UnexpectedStoredAction,
}

// The operation class can become more restrictive before the next catalog check.
pub(crate) fn promote<C: PromotionCatalog>(
    catalog: &mut C,
    facts: &PromotionFacts,
    task: &mut Task,
) -> Result<bool, PromotionError<C::Error>> {
    use PromotionError::Catalog;

    catalog.check_service().map_err(Catalog)?;
    if *task == Task::Drop && indexed_drop(catalog).map_err(Catalog)? {
        *task = Task::TableRedefinition;
    }

    if matches!(
        *task,
        Task::Drop | Task::AddOffline | Task::ColumnRedefinition
    ) && !(catalog.drop_instant_enabled() && *task == Task::Drop)
        && retains_stored_column(catalog, facts)?
    {
        *task = Task::TableRedefinition;
    }

    if matches!(
        *task,
        Task::Modify
            | Task::Drop
            | Task::AddOffline
            | Task::ColumnRedefinition
            | Task::TableRedefinition
            | Task::AlterPartition
    ) {
        for slot in 0..facts.action_count {
            if catalog.modifies_partition_key(slot).map_err(Catalog)? {
                *task = Task::AlterPartition;
                break;
            }
        }
    }

    if *task == Task::Drop && facts.lob_drops > 0 {
        let mut lob_columns = 0;
        while let Some(lob) = catalog.next_lob_column().map_err(Catalog)? {
            lob_columns += u64::from(lob);
        }
        return Ok(facts.lob_drops == lob_columns);
    }
    Ok(false)
}

fn indexed_drop<C: PromotionCatalog>(catalog: &mut C) -> Result<bool, C::Error> {
    let index_count = catalog.load_indexes()?;
    let drops = catalog.load_dropped_columns()?;
    for index in 0..index_count {
        catalog.select_index(index)?;
        for slot in 0..drops {
            if catalog.index_contains_dropped_column(slot)? {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn retains_stored_column<C: PromotionCatalog>(
    catalog: &C,
    facts: &PromotionFacts,
) -> Result<bool, PromotionError<C::Error>> {
    let mut count = 0i64;
    for slot in 0..facts.original_count {
        count += i64::from(
            catalog
                .original_has_stored_column(slot)
                .map_err(PromotionError::Catalog)?,
        );
    }
    for slot in 0..facts.action_count {
        let action = catalog
            .stored_action(slot)
            .map_err(PromotionError::Catalog)?;
        if action.stored_generated {
            match action.operation {
                Operation::Add => return Ok(true),
                Operation::Drop => count -= 1,
                _ => return Err(PromotionError::UnexpectedStoredAction),
            }
        }
    }
    Ok(count > 0)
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

#[cfg(test)]
mod promotion_tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::VecDeque;

    struct Catalog {
        reads: RefCell<Vec<&'static str>>,
        indexed: bool,
        instant: bool,
        stored: bool,
        operation: Operation,
        partition: Result<bool, &'static str>,
        lobs: VecDeque<bool>,
    }

    impl Default for Catalog {
        fn default() -> Self {
            Self {
                reads: RefCell::new(Vec::new()),
                indexed: false,
                instant: false,
                stored: false,
                operation: Operation::Modify,
                partition: Ok(false),
                lobs: VecDeque::new(),
            }
        }
    }

    impl PromotionCatalog for Catalog {
        type Error = &'static str;

        fn check_service(&self) -> Result<(), Self::Error> {
            self.reads.borrow_mut().push("service");
            Ok(())
        }

        fn load_indexes(&mut self) -> Result<usize, Self::Error> {
            self.reads.get_mut().push("indexes");
            Ok(1)
        }

        fn load_dropped_columns(&mut self) -> Result<usize, Self::Error> {
            self.reads.get_mut().push("drops");
            Ok(1)
        }

        fn select_index(&mut self, _: usize) -> Result<(), Self::Error> {
            self.reads.get_mut().push("index");
            Ok(())
        }

        fn index_contains_dropped_column(&self, _: usize) -> Result<bool, Self::Error> {
            self.reads.borrow_mut().push("member");
            Ok(self.indexed)
        }

        fn drop_instant_enabled(&self) -> bool {
            self.reads.borrow_mut().push("instant");
            self.instant
        }

        fn original_has_stored_column(&self, _: usize) -> Result<bool, Self::Error> {
            self.reads.borrow_mut().push("stored original");
            Ok(self.stored)
        }

        fn stored_action(&self, _: usize) -> Result<StoredAction, Self::Error> {
            self.reads.borrow_mut().push("stored action");
            Ok(StoredAction {
                stored_generated: self.operation != Operation::Modify,
                operation: self.operation,
            })
        }

        fn modifies_partition_key(&self, _: usize) -> Result<bool, Self::Error> {
            self.reads.borrow_mut().push("partition");
            self.partition
        }

        fn next_lob_column(&mut self) -> Result<Option<bool>, Self::Error> {
            self.reads.get_mut().push("lob");
            Ok(self.lobs.pop_front())
        }
    }

    fn facts(lob_drops: u64) -> PromotionFacts {
        PromotionFacts {
            original_count: 1,
            action_count: 1,
            lob_drops,
        }
    }

    #[test]
    fn indexed_drop_wins_before_generated_and_lob_reads() {
        let mut catalog = Catalog {
            indexed: true,
            stored: true,
            partition: Err("partition unavailable"),
            ..Catalog::default()
        };
        let mut task = Task::Drop;
        assert_eq!(
            promote(&mut catalog, &facts(1), &mut task),
            Err(PromotionError::Catalog("partition unavailable"))
        );
        assert_eq!(task, Task::TableRedefinition);
        assert_eq!(
            *catalog.reads.get_mut(),
            [
                "service",
                "indexes",
                "drops",
                "index",
                "member",
                "partition"
            ]
        );
    }

    #[test]
    fn retained_generated_columns_promote_before_partition_override() {
        let mut catalog = Catalog {
            stored: true,
            ..Catalog::default()
        };
        let mut task = Task::ColumnRedefinition;
        assert_eq!(promote(&mut catalog, &facts(0), &mut task), Ok(false));
        assert_eq!(task, Task::TableRedefinition);
        assert_eq!(
            *catalog.reads.get_mut(),
            [
                "service",
                "instant",
                "stored original",
                "stored action",
                "partition"
            ]
        );

        task = Task::ColumnRedefinition;
        catalog.operation = Operation::Drop;
        catalog.partition = Ok(true);
        assert_eq!(promote(&mut catalog, &facts(0), &mut task), Ok(false));
        assert_eq!(task, Task::AlterPartition);
    }

    #[test]
    fn instant_drop_scans_lobs_only_when_some_are_dropped() {
        let mut catalog = Catalog {
            instant: true,
            stored: true,
            lobs: [true, false, true].into(),
            ..Catalog::default()
        };
        let mut task = Task::Drop;
        assert_eq!(promote(&mut catalog, &facts(1), &mut task), Ok(false));
        assert_eq!(task, Task::Drop);
        assert_eq!(
            *catalog.reads.get_mut(),
            [
                "service",
                "indexes",
                "drops",
                "index",
                "member",
                "instant",
                "partition",
                "lob",
                "lob",
                "lob",
                "lob"
            ]
        );

        catalog.lobs = [true, false, true].into();
        assert_eq!(promote(&mut catalog, &facts(2), &mut task), Ok(true));
        assert_eq!(task, Task::Drop);

        catalog.reads.get_mut().clear();
        assert_eq!(promote(&mut catalog, &facts(0), &mut task), Ok(false));
        assert!(!catalog.reads.get_mut().contains(&"lob"));
    }
}
