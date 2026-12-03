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

use crate::alter_table_tasks::{Task, Work};

pub(crate) struct Request {
    pub task: Task,
    pub columns: bool,
    pub rename: bool,
    pub force: bool,
    pub partitions: bool,
    pub applies_constraints: bool,
    pub convert_character: bool,
    pub index_count: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Step {
    InvalidateDependencies,
    ApplyPrimaryKey,
    ModifyNotNullValidation,
    MarkAutoincrement,
    GuardForce,
    ApplyColumnChanges,
    CreateHiddenTable { bind_tablets: bool },
    ApplyPartitionChanges,
    ApplyConstraints,
    ConvertCharacter,
    LowerLobThreshold,
    StoreSchema { associate_hidden: bool },
    GuardConflictingTask,
    SubmitSingleTableTask,
    SubmitDoubleTableTask,
}

pub(crate) trait Transaction {
    type Error;

    fn primary_key_action(&self, slot: usize) -> Result<bool, Self::Error>;
    fn needs_not_null_validation(&mut self) -> Result<bool, Self::Error>;
    fn decreases_lob_threshold(&self) -> bool;
    fn apply(&mut self, step: Step) -> Result<(), Self::Error>;
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Error<E> {
    Transaction(E),
    InvalidTask,
}

pub(crate) fn invalidates_dependencies(columns: bool, rename: bool) -> bool {
    columns || rename
}

pub(crate) fn execute<T: Transaction>(
    transaction: &mut T,
    request: &Request,
) -> Result<(), Error<T::Error>> {
    execute_steps(transaction, request).map_err(Error::Transaction)?;
    let submit = match request.task.work() {
        Work::SingleTable => Step::SubmitSingleTableTask,
        Work::DoubleTable => {
            transaction
                .apply(Step::GuardConflictingTask)
                .map_err(Error::Transaction)?;
            Step::SubmitDoubleTableTask
        }
        Work::Metadata => return Err(Error::InvalidTask),
    };
    transaction.apply(submit).map_err(Error::Transaction)
}

fn execute_steps<T: Transaction>(transaction: &mut T, request: &Request) -> Result<(), T::Error> {
    if invalidates_dependencies(request.columns, request.rename) {
        transaction.apply(Step::InvalidateDependencies)?;
    }
    for slot in 0..request.index_count {
        if transaction.primary_key_action(slot)? {
            transaction.apply(Step::ApplyPrimaryKey)?;
            break;
        }
    }
    if request.task == Task::Redefinition && transaction.needs_not_null_validation()? {
        transaction.apply(Step::ModifyNotNullValidation)?;
    }
    if request.columns || request.force {
        if request.task == Task::ModifyAutoincrement {
            transaction.apply(Step::MarkAutoincrement)?;
        } else {
            transaction.apply(if request.force {
                Step::GuardForce
            } else {
                Step::ApplyColumnChanges
            })?;
            transaction.apply(Step::CreateHiddenTable {
                bind_tablets: matches!(
                    request.task,
                    Task::AddOffline | Task::Drop | Task::ColumnRedefinition
                ),
            })?;
        }
    }
    if request.partitions {
        transaction.apply(Step::ApplyPartitionChanges)?;
    }
    if request.applies_constraints && matches!(request.task, Task::Redefinition | Task::Modify) {
        transaction.apply(Step::ApplyConstraints)?;
    }
    if request.convert_character {
        transaction.apply(Step::ConvertCharacter)?;
    }
    if request.task == Task::Redefinition && transaction.decreases_lob_threshold() {
        transaction.apply(Step::LowerLobThreshold)?;
        transaction.apply(Step::CreateHiddenTable {
            bind_tablets: false,
        })?;
    }
    transaction.apply(Step::StoreSchema {
        associate_hidden: request.task != Task::ModifyAutoincrement,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[derive(Debug, PartialEq, Eq)]
    enum Event {
        Index(usize),
        NotNull,
        Lob,
        Run(Step),
    }

    #[derive(Default)]
    struct Trace {
        events: RefCell<Vec<Event>>,
        primary_slot: Option<usize>,
        modify_not_null: bool,
        lob_decreases: bool,
        fail_at: Option<Step>,
    }

    impl Transaction for Trace {
        type Error = Step;

        fn primary_key_action(&self, slot: usize) -> Result<bool, Step> {
            self.events.borrow_mut().push(Event::Index(slot));
            Ok(self.primary_slot == Some(slot))
        }

        fn needs_not_null_validation(&mut self) -> Result<bool, Step> {
            self.events.get_mut().push(Event::NotNull);
            Ok(self.modify_not_null)
        }

        fn decreases_lob_threshold(&self) -> bool {
            self.events.borrow_mut().push(Event::Lob);
            self.lob_decreases
        }

        fn apply(&mut self, step: Step) -> Result<(), Step> {
            self.events.get_mut().push(Event::Run(step));
            if self.fail_at == Some(step) {
                Err(step)
            } else {
                Ok(())
            }
        }
    }

    const REQUEST: Request = Request {
        task: Task::Redefinition,
        columns: true,
        rename: false,
        force: false,
        partitions: false,
        applies_constraints: false,
        convert_character: false,
        index_count: 0,
    };

    #[test]
    fn runs_physical_steps_before_publishing_task_record() {
        use Event::Run;
        use Step::*;

        let mut trace = Trace {
            primary_slot: Some(1),
            modify_not_null: true,
            lob_decreases: true,
            ..Trace::default()
        };
        let request = Request {
            partitions: true,
            applies_constraints: true,
            convert_character: true,
            index_count: 3,
            ..REQUEST
        };
        assert_eq!(execute(&mut trace, &request), Ok(()));
        assert_eq!(
            trace.events.into_inner(),
            [
                Run(InvalidateDependencies),
                Event::Index(0),
                Event::Index(1),
                Run(ApplyPrimaryKey),
                Event::NotNull,
                Run(ModifyNotNullValidation),
                Run(ApplyColumnChanges),
                Run(CreateHiddenTable {
                    bind_tablets: false
                }),
                Run(ApplyPartitionChanges),
                Run(ApplyConstraints),
                Run(ConvertCharacter),
                Event::Lob,
                Run(LowerLobThreshold),
                Run(CreateHiddenTable {
                    bind_tablets: false
                }),
                Run(StoreSchema {
                    associate_hidden: true
                }),
                Run(GuardConflictingTask),
                Run(SubmitDoubleTableTask),
            ]
        );
    }

    #[test]
    fn distinguishes_bound_hidden_tables_and_single_table_autoincrement() {
        use Event::Run;
        use Step::*;

        let mut trace = Trace::default();
        let request = Request {
            task: Task::ColumnRedefinition,
            ..REQUEST
        };
        assert_eq!(execute(&mut trace, &request), Ok(()));
        assert!(trace
            .events
            .into_inner()
            .contains(&Run(CreateHiddenTable { bind_tablets: true })));

        let mut trace = Trace::default();
        let request = Request {
            task: Task::ModifyAutoincrement,
            ..REQUEST
        };
        assert_eq!(execute(&mut trace, &request), Ok(()));
        assert_eq!(
            trace.events.into_inner(),
            [
                Run(InvalidateDependencies),
                Run(MarkAutoincrement),
                Run(StoreSchema {
                    associate_hidden: false
                }),
                Run(SubmitSingleTableTask),
            ]
        );
    }

    #[test]
    fn stops_before_submission_after_a_step_fails() {
        use Event::Run;
        use Step::*;

        let mut trace = Trace {
            fail_at: Some(ApplyColumnChanges),
            ..Trace::default()
        };
        assert_eq!(
            execute(&mut trace, &REQUEST),
            Err(Error::Transaction(ApplyColumnChanges))
        );
        assert_eq!(
            trace.events.into_inner(),
            [
                Run(InvalidateDependencies),
                Event::NotNull,
                Run(ApplyColumnChanges)
            ]
        );

        let mut trace = Trace {
            fail_at: Some(GuardConflictingTask),
            ..Trace::default()
        };
        let request = Request {
            force: true,
            columns: false,
            ..REQUEST
        };
        assert_eq!(
            execute(&mut trace, &request),
            Err(Error::Transaction(GuardConflictingTask))
        );
        assert_eq!(
            trace.events.into_inner(),
            [
                Event::NotNull,
                Run(GuardForce),
                Run(CreateHiddenTable {
                    bind_tablets: false
                }),
                Event::Lob,
                Run(StoreSchema {
                    associate_hidden: true
                }),
                Run(GuardConflictingTask),
            ]
        );
    }
}
