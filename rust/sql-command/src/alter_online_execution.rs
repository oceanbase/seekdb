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

use crate::{alter_offline_execution::invalidates_dependencies, alter_table_tasks::Task};

#[derive(Clone, Copy)]
pub(crate) enum ConstraintAction {
    None,
    Add,
    ChangeState,
    Other,
}

impl ConstraintAction {
    fn validates(self) -> bool {
        matches!(self, Self::Add | Self::ChangeState)
    }
}

pub(crate) struct ForeignKey {
    pub checks_enabled: bool,
    pub needs_validation: bool,
    pub validates: bool,
    pub changes_state: bool,
    pub changes_validation: bool,
}

impl ForeignKey {
    pub(crate) fn defers_activation(&self) -> bool {
        self.checks_enabled
            && self.needs_validation
            && self.validates
            && (!self.changes_state || self.changes_validation)
    }
}

pub(crate) enum Nullability {
    NoValidation,
    ExistingColumns,
    NewColumns,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Partition {
    Other,
    Add,
    Drop,
    Truncate,
    Rename,
    AddSub,
    DropSub,
    TruncateSub,
    RenameSub,
}

impl Partition {
    fn drops_tablets(self) -> bool {
        matches!(
            self,
            Self::Drop | Self::DropSub | Self::Truncate | Self::TruncateSub
        )
    }

    fn adds_tablets(self) -> bool {
        matches!(self, Self::Add | Self::AddSub)
    }

    fn truncates(self) -> bool {
        matches!(self, Self::Truncate | Self::TruncateSub)
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Request {
    pub task: Task,
    pub columns: bool,
    pub indexes: bool,
    pub constraint: ConstraintAction,
    pub partition: Partition,
    pub alters_partitions: bool,
    pub converts_charset: bool,
    pub rename: bool,
    pub user_table: bool,
    pub update_index_options: bool,
}

pub(crate) struct Options {
    pub alter_options: bool,
    pub has_options: bool,
    pub progressive_merge: bool,
    pub idempotent: bool,
    pub has_foreign_key_updates: bool,
    pub rename: bool,
    pub auto_increment_option: bool,
    pub has_auto_increment: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Step {
    SnapshotValidation,
    DeferForeignKey,
    DeferNotNull,
    HideNewNotNullColumns,
    IncreaseProgressiveRound,
    InvalidateDependencies,
    CheckEmptyIndex,
    LockRename,
    ApplyColumns,
    NormalizeAutoIncrement,
    ApplyOptions(bool),
    BuildRenameDefense,
    LockOptions(bool),
    ApplyForeignKeys,
    RebuildRenameTriggers,
    ApplyIndexes,
    ApplyConstraints,
    ApplyPartitionSchema,
    UpdateAutoIncrement,
    StoreSchema {
        partitions: bool,
        operation: Partition,
    },
    ReplaceMockForeignKeyParent,
    StoreMockForeignKeyParents,
    StoreIndexSchemaVersions,
    PreparePartitionTablets,
    DropPartitionTablets,
    CreatePartitionTablets(bool),
    CleanupInstantDrop,
    SubmitIndexTasks {
        include_increments: bool,
        include_decrements: bool,
    },
    RecordConstraintValidation,
    RecordForeignKeyValidation,
}

pub(crate) trait Transaction {
    type Error;

    fn options(&self) -> Options;
    fn empty_index_fast_path(&self) -> bool;
    fn copied_foreign_keys(&self) -> usize;
    fn apply(&mut self, step: Step) -> Result<(), Self::Error>;
}

pub(crate) fn prepare_validation<E>(
    constraint: ConstraintAction,
    foreign_key_count: usize,
    foreign_key: Option<ForeignKey>,
    transaction: &mut impl ValidationPreparation<Error = E>,
) -> Result<(), E> {
    if constraint.validates() || foreign_key_count > 0 {
        transaction.prepare(Step::SnapshotValidation)?;
    }
    if let Some(foreign_key) = foreign_key.filter(|key| key.checks_enabled && key.needs_validation)
    {
        if foreign_key.defers_activation() {
            transaction.prepare(Step::DeferForeignKey)?;
        }
    } else {
        match transaction.not_null_plan()? {
            Nullability::ExistingColumns => transaction.prepare(Step::DeferNotNull)?,
            Nullability::NewColumns => transaction.prepare(Step::HideNewNotNullColumns)?,
            Nullability::NoValidation => {}
        }
    }
    Ok(())
}

pub(crate) trait ValidationPreparation {
    type Error;

    fn not_null_plan(&mut self) -> Result<Nullability, Self::Error>;
    fn prepare(&mut self, step: Step) -> Result<(), Self::Error>;
}

pub(crate) fn guard_drop_columns(has_drops: bool, instant: bool, task: Task) -> bool {
    !has_drops || (instant && task == Task::DropInstant)
}

pub(crate) fn progressive_round<E>(
    columns: bool,
    alter_options: bool,
    progressive_merge: bool,
    compare_columns: impl FnOnce() -> Result<bool, E>,
) -> Result<bool, E> {
    if columns {
        compare_columns()
    } else {
        Ok(alter_options && progressive_merge)
    }
}

pub(crate) fn execute<T: Transaction>(
    transaction: &mut T,
    request: Request,
) -> Result<(), T::Error> {
    let rename_lock = request.rename && request.user_table;
    let initial = transaction.options();
    if invalidates_dependencies(request.columns, initial.alter_options && request.rename) {
        transaction.apply(Step::InvalidateDependencies)?;
    }
    if request.indexes
        && !request.columns
        && !initial.alter_options
        && !request.alters_partitions
        && !request.converts_charset
        && matches!(request.constraint, ConstraintAction::None)
    {
        transaction.apply(Step::CheckEmptyIndex)?;
    }
    if rename_lock {
        transaction.apply(Step::LockRename)?;
    }
    let columns = if request.columns {
        transaction.apply(Step::ApplyColumns)
    } else {
        Ok(())
    };
    // Normalize the scratch schema even when a column write fails.
    let normalize = if transaction.options().has_auto_increment {
        Ok(())
    } else {
        transaction.apply(Step::NormalizeAutoIncrement)
    };
    columns?;
    normalize?;

    transaction.apply(Step::ApplyOptions(
        request.update_index_options || rename_lock,
    ))?;
    if rename_lock {
        transaction.apply(Step::BuildRenameDefense)?;
    }
    let options = transaction.options();
    if !rename_lock && options.has_options {
        transaction.apply(Step::LockOptions(
            options.idempotent && options.progressive_merge,
        ))?;
    }
    if options.has_foreign_key_updates {
        transaction.apply(Step::ApplyForeignKeys)?;
    }
    if transaction.options().rename {
        transaction.apply(Step::RebuildRenameTriggers)?;
    }
    if request.indexes {
        transaction.apply(Step::ApplyIndexes)?;
    }
    if !matches!(request.constraint, ConstraintAction::None) {
        transaction.apply(Step::ApplyConstraints)?;
    }
    if request.alters_partitions {
        transaction.apply(Step::ApplyPartitionSchema)?;
    }
    let options = transaction.options();
    if options.auto_increment_option && options.has_auto_increment {
        transaction.apply(Step::UpdateAutoIncrement)?;
    }
    transaction.apply(Step::StoreSchema {
        partitions: request.alters_partitions,
        operation: request.partition,
    })?;
    if transaction.options().rename {
        transaction.apply(Step::ReplaceMockForeignKeyParent)?;
    }
    transaction.apply(Step::StoreMockForeignKeyParents)?;
    transaction.apply(Step::StoreIndexSchemaVersions)?;
    transaction.apply(Step::PreparePartitionTablets)?;
    if request.partition.drops_tablets() {
        transaction.apply(Step::DropPartitionTablets)?;
    }
    if request.partition.adds_tablets() || request.partition.truncates() {
        transaction.apply(Step::CreatePartitionTablets(
            request.partition.adds_tablets(),
        ))?;
    }
    if request.task == Task::DropInstant {
        transaction.apply(Step::CleanupInstantDrop)?;
    }
    if !transaction.empty_index_fast_path()
        && matches!(
            request.task,
            Task::Normal | Task::CreateIndex | Task::CreateLocalPartitionedIndex
        )
    {
        transaction.apply(Step::SubmitIndexTasks {
            include_increments: request.partition.truncates(),
            include_decrements: request.partition.drops_tablets(),
        })?;
    }
    if request.constraint.validates() {
        transaction.apply(Step::RecordConstraintValidation)?;
    } else if transaction.copied_foreign_keys() != 0 {
        transaction.apply(Step::RecordForeignKeyValidation)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Trace {
        steps: Vec<Step>,
        alter_options: bool,
        empty_index: bool,
        fail_on: Option<Step>,
        not_null_reads: usize,
    }

    impl Transaction for Trace {
        type Error = Step;

        fn options(&self) -> Options {
            Options {
                alter_options: self.alter_options,
                has_options: true,
                progressive_merge: true,
                idempotent: true,
                has_foreign_key_updates: false,
                rename: false,
                auto_increment_option: false,
                has_auto_increment: true,
            }
        }

        fn empty_index_fast_path(&self) -> bool {
            self.empty_index
        }

        fn copied_foreign_keys(&self) -> usize {
            0
        }

        fn apply(&mut self, step: Step) -> Result<(), Step> {
            self.steps.push(step);
            if self.fail_on == Some(step) {
                Err(step)
            } else {
                Ok(())
            }
        }
    }

    impl ValidationPreparation for Trace {
        type Error = Step;

        fn not_null_plan(&mut self) -> Result<Nullability, Step> {
            self.not_null_reads += 1;
            Ok(Nullability::ExistingColumns)
        }

        fn prepare(&mut self, step: Step) -> Result<(), Step> {
            self.apply(step)
        }
    }

    const REQUEST: Request = Request {
        task: Task::Normal,
        columns: false,
        indexes: false,
        constraint: ConstraintAction::None,
        partition: Partition::Other,
        alters_partitions: false,
        converts_charset: false,
        rename: false,
        user_table: true,
        update_index_options: false,
    };

    #[test]
    fn copies_validation_input_before_selecting_fk_or_not_null_work() {
        let facts = ForeignKey {
            checks_enabled: true,
            needs_validation: true,
            validates: true,
            changes_state: true,
            changes_validation: false,
        };
        let mut trace = Trace::default();
        assert_eq!(
            prepare_validation(ConstraintAction::Add, 1, Some(facts), &mut trace),
            Ok(())
        );
        assert_eq!(trace.steps, [Step::SnapshotValidation]);
        assert_eq!(trace.not_null_reads, 0);

        let mut trace = Trace::default();
        assert_eq!(
            prepare_validation(ConstraintAction::Add, 0, None, &mut trace),
            Ok(())
        );
        assert_eq!(trace.steps, [Step::SnapshotValidation, Step::DeferNotNull]);
        assert_eq!(trace.not_null_reads, 1);
    }

    #[test]
    fn truncation_drops_then_creates_and_passes_both_tablet_sets_to_indexes() {
        let mut trace = Trace::default();
        let request = Request {
            partition: Partition::TruncateSub,
            alters_partitions: true,
            ..REQUEST
        };
        assert_eq!(execute(&mut trace, request), Ok(()));
        assert_eq!(
            &trace.steps[trace.steps.len() - 4..],
            [
                Step::PreparePartitionTablets,
                Step::DropPartitionTablets,
                Step::CreatePartitionTablets(false),
                Step::SubmitIndexTasks {
                    include_increments: true,
                    include_decrements: true
                },
            ]
        );
    }

    #[test]
    fn preserves_empty_index_fast_path_and_stops_on_errors() {
        let mut trace = Trace {
            empty_index: true,
            ..Trace::default()
        };
        assert_eq!(
            execute(
                &mut trace,
                Request {
                    indexes: true,
                    ..REQUEST
                }
            ),
            Ok(())
        );
        assert!(trace.steps.contains(&Step::CheckEmptyIndex));
        assert!(trace.steps.contains(&Step::ApplyIndexes));
        assert!(!trace
            .steps
            .iter()
            .any(|step| matches!(step, Step::SubmitIndexTasks { .. })));

        let mut trace = Trace {
            fail_on: Some(Step::LockRename),
            ..Trace::default()
        };
        assert_eq!(
            execute(
                &mut trace,
                Request {
                    rename: true,
                    columns: true,
                    ..REQUEST
                }
            ),
            Err(Step::LockRename)
        );
        assert_eq!(
            trace.steps,
            [Step::InvalidateDependencies, Step::LockRename]
        );
    }

    #[test]
    fn does_not_probe_for_mixed_index_alterations() {
        let indexes = Request {
            indexes: true,
            ..REQUEST
        };
        for request in [
            Request {
                columns: true,
                ..indexes
            },
            Request {
                alters_partitions: true,
                ..indexes
            },
            Request {
                converts_charset: true,
                ..indexes
            },
            Request {
                constraint: ConstraintAction::Add,
                ..indexes
            },
        ] {
            let mut trace = Trace::default();
            assert_eq!(execute(&mut trace, request), Ok(()));
            assert!(!trace.steps.contains(&Step::CheckEmptyIndex));
        }
        let mut trace = Trace {
            alter_options: true,
            ..Trace::default()
        };
        assert_eq!(execute(&mut trace, indexes), Ok(()));
        assert!(!trace.steps.contains(&Step::CheckEmptyIndex));
    }
}
