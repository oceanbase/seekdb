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

pub mod account_lock;
pub mod account_management;
mod bridge;
mod schema_identifier;
mod catalog_outline;
pub mod analyze_table;
pub mod cache;
pub mod check_constraint;
mod constraint_cleanup;
mod constraint_diagnostic;
mod constraint_lifecycle;
mod constraint_snapshot;
mod constraint_validation_task;
mod create_catalog;
mod expression_determinism;
mod view_generation;
mod view_persistence;
mod schema_dependency;
mod serial_create;
pub mod column_definition;
mod column_default;
mod column_attributes;
mod generated_column;
mod scalar_table_option;
mod row_width;
mod alter_category_tasks;
mod alter_column_admission;
mod alter_column_dependencies;
mod alter_column_rewrite;
mod alter_column_route;
mod alter_column_tasks;
mod alter_index_tasks;
mod alter_offline_execution;
mod alter_online_execution;
mod alter_online_index;
mod alter_online_submission;
mod alter_table_tasks;
mod column_storage_type;
mod schema_columns;
mod storage_chunk;
mod collection_definition;
mod enum_set_definition;
pub mod configuration;
pub mod database;
pub mod database_definition;
pub mod ddl_parallelism;
pub mod ddl_wait;
mod digest;
pub mod ddl_history;
pub mod foreign_key;
pub mod index_build;
pub mod index_definition;
mod index_domain;
mod index_columns;
mod index_key;
mod index_name;
mod index_options;
mod mock_fk_parent;
pub mod index_drop;
pub mod object_privileges;
pub mod outline_command;
pub mod package_command;
mod partition_append;
mod partition_bound_order;
pub mod partition_definition;
mod partition_exchange;
mod partition_exchange_compatibility;
mod partition_expression;
mod partition_identifiers;
pub mod partition_keys;
mod primary_key;
mod partition_list_membership;
mod partition_names;
mod partition_schema_format;
mod partition_values;
pub mod recycle_objects;
pub mod role_membership;
pub mod routine_definition;
pub mod routine_mutation;
pub mod session_management;
pub mod storage_admin;
pub mod system_variables;
mod sql_text;
pub mod table_comparison;
pub mod table_copy;
pub mod table_alteration;
mod create_auxiliary;
mod create_persistence;
pub mod table_creation;
mod table_elements;
mod table_storage;
pub mod table_mutation;
pub mod task;
pub mod trigger_binding;
pub mod trigger_lifecycle;
pub mod password_change;
pub mod role_activation;
pub mod user_creation;
pub mod view_definition;

use cache::{CacheCommand, CacheService};
use configuration::{Configuration, ConfigurationService};
use sql_parser::{Node, NodeKind};
use storage_admin::{StorageCommand, StorageOutcome, StorageService};
use task::{TaskCancellation, TaskCancellationService, TaskIdError};

/// A bound management command owns its inputs and can outlive the syntax tree.
#[derive(Debug)]
pub enum ManagementCommand {
    FlushPrivileges,
    SuspendMerge,
    ResumeMerge,
    ClearMergeError,
    CancelTask(TaskCancellation),
    Storage(StorageCommand),
    Configuration(Configuration),
    Cache(CacheCommand),
}

#[derive(Debug, PartialEq, Eq)]
pub enum ManagementBindError {
    EmptyTaskId,
    ManualIoCalibrationUnsupported,
    Storage(storage_admin::BindError),
}

#[derive(Debug, PartialEq, Eq)]
pub enum ManagementError<E> {
    Service(E),
    TaskId(TaskIdError),
}

/// Operations supplied by the service that owns compaction state.
pub trait MergeService {
    type Error;

    fn suspend_merge(&mut self) -> Result<(), Self::Error>;
    fn resume_merge(&mut self) -> Result<(), Self::Error>;
    fn clear_merge_error(&mut self) -> Result<(), Self::Error>;
}

impl ManagementCommand {
    pub fn bind(statement: &Node) -> Result<Option<Self>, ManagementBindError> {
        let command = match statement.kind() {
            NodeKind::FlushPrivileges => Self::FlushPrivileges,
            NodeKind::SuspendMerge => Self::SuspendMerge,
            NodeKind::ResumeMerge => Self::ResumeMerge,
            NodeKind::ClearMergeError => Self::ClearMergeError,
            NodeKind::CancelTask => {
                let id = statement
                    .cancel_task_id()
                    .ok_or(ManagementBindError::EmptyTaskId)?;
                let task =
                    TaskCancellation::new(id).map_err(|_| ManagementBindError::EmptyTaskId)?;
                Self::CancelTask(task)
            }
            NodeKind::RefreshIoCalibration => {
                return Err(ManagementBindError::ManualIoCalibrationUnsupported);
            }
            _ => {
                return StorageCommand::bind(statement)
                    .map(|command| command.map(Self::Storage))
                    .map_err(ManagementBindError::Storage)
            }
        };
        Ok(Some(command))
    }

    pub fn execute<S, E>(
        &self,
        service: &mut S,
        trace_capacity: usize,
    ) -> Result<StorageOutcome, ManagementError<E>>
    where
        S: MergeService<Error = E>
            + TaskCancellationService<Error = E>
            + StorageService<Error = E>
            + ConfigurationService<Error = E>
            + CacheService<Error = E>,
    {
        match self {
            Self::Configuration(configuration) => configuration.execute(service),
            Self::Cache(command) => command.execute(service),
            Self::FlushPrivileges => Ok(()),
            Self::SuspendMerge => service.suspend_merge(),
            Self::ResumeMerge => service.resume_merge(),
            Self::ClearMergeError => service.clear_merge_error(),
            Self::CancelTask(task) => {
                let id = task
                    .identifier(trace_capacity)
                    .map_err(ManagementError::TaskId)?;
                service.cancel_task(id)
            }
            Self::Storage(command) => {
                return command.execute(service).map_err(ManagementError::Service)
            }
        }
        .map(|()| StorageOutcome::Done)
        .map_err(ManagementError::Service)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sql_parser::{parse, ParseMode, SqlMode, StackBounds};

    #[derive(Default)]
    struct MergeState {
        suspended: bool,
        has_error: bool,
    }

    impl MergeService for MergeState {
        type Error = &'static str;

        fn suspend_merge(&mut self) -> Result<(), Self::Error> {
            self.suspended = true;
            Ok(())
        }

        fn resume_merge(&mut self) -> Result<(), Self::Error> {
            self.suspended = false;
            Ok(())
        }

        fn clear_merge_error(&mut self) -> Result<(), Self::Error> {
            if self.suspended {
                return Err("service unavailable");
            }
            self.has_error = false;
            Ok(())
        }
    }

    impl TaskCancellationService for MergeState {
        type Error = &'static str;

        fn cancel_task(&mut self, _: task::TaskIdentifier<'_>) -> Result<(), Self::Error> {
            Err("task not found")
        }
    }

    impl ConfigurationService for MergeState {
        type Error = &'static str;

        fn update(&mut self, _: &[configuration::Parameter]) -> Result<(), Self::Error> {
            Err("unexpected configuration update")
        }
    }

    impl StorageService for MergeState {
        type Error = &'static str;

        fn minor_freeze(&mut self, _: Option<std::num::NonZeroU64>) -> Result<(), Self::Error> {
            Err("unexpected minor freeze")
        }

        fn major_freeze(&mut self) -> Result<StorageOutcome, Self::Error> {
            Ok(StorageOutcome::MajorFreezePending)
        }

        fn tablet_major_freeze(&mut self, _: std::num::NonZeroU64) -> Result<(), Self::Error> {
            Err("unexpected tablet freeze")
        }

        fn transition_role(
            &mut self,
            _: sql_parser::RoleTransition,
            _: bool,
        ) -> Result<(), Self::Error> {
            Err("unexpected role transition")
        }

        fn set_tracepoint(&mut self, _: &storage_admin::Tracepoint) -> Result<(), Self::Error> {
            Err("unexpected tracepoint")
        }
    }

    #[test]
    fn zero_tablet_uses_global_major_freeze() {
        let request = bind(b"ALTER SYSTEM MAJOR FREEZE TABLET_ID = 0")
            .unwrap()
            .unwrap();
        let result = request.execute(&mut MergeState::default(), 200);
        assert_eq!(result, Ok(StorageOutcome::MajorFreezePending));
    }

    impl CacheService for MergeState {
        type Error = &'static str;

        fn evict(&mut self, _: cache::CacheEviction<'_>) -> Result<(), Self::Error> {
            Err("unexpected cache operation")
        }
    }

    fn bind(sql: &[u8]) -> Result<Option<ManagementCommand>, ManagementBindError> {
        let parsed = parse(
            sql,
            SqlMode::default(),
            ParseMode::Sql,
            StackBounds {
                low: 0,
                high: usize::MAX,
            },
        )
        .expect("valid SQL");
        ManagementCommand::bind(parsed.root())
    }

    #[test]
    fn executes_bound_merge_commands() {
        let suspend = bind(b"ALTER SYSTEM SUSPEND MERGE").unwrap().unwrap();
        let resume = bind(b"ALTER SYSTEM RESUME MERGE").unwrap().unwrap();
        let clear_error = bind(b"ALTER SYSTEM CLEAR MERGE ERROR").unwrap().unwrap();
        assert!(bind(b"SELECT 1").unwrap().is_none());

        let mut state = MergeState {
            suspended: false,
            has_error: true,
        };
        suspend.execute(&mut state, 200).unwrap();
        assert!(state.suspended);
        assert_eq!(
            clear_error.execute(&mut state, 200),
            Err(ManagementError::Service("service unavailable"))
        );
        assert!(state.has_error);
        resume.execute(&mut state, 200).unwrap();
        assert!(!state.suspended);
        clear_error.execute(&mut state, 200).unwrap();
        assert!(!state.has_error);
    }

    #[test]
    fn validates_task_id_before_cancellation() {
        assert!(bind(b"ALTER SYSTEM CANCEL TASK ''").is_err());
        let mut state = MergeState::default();
        for (sql, expected) in [
            (
                b"ALTER SYSTEM CANCEL TASK 'Y1-0000000000000001-0-0'".as_slice(),
                ManagementError::Service("task not found"),
            ),
            (
                b"ALTER SYSTEM CANCEL TASK 'Z00002-0000000000000001-0-0'".as_slice(),
                ManagementError::TaskId(TaskIdError::Invalid),
            ),
            (
                b"ALTER SYSTEM CANCEL TASK 'Y1-00000000000000001-0-0'".as_slice(),
                ManagementError::TaskId(TaskIdError::Invalid),
            ),
        ] {
            let command = bind(sql).unwrap().unwrap();
            assert_eq!(command.execute(&mut state, 200), Err(expected));
        }
        let command = bind(b"ALTER SYSTEM CANCEL TASK 'unalignable task'")
            .unwrap()
            .unwrap();
        assert_eq!(
            command.execute(&mut state, 10),
            Err(ManagementError::TaskId(TaskIdError::TooLong))
        );
    }
}
