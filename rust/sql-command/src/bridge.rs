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

use crate::account_lock::{
    self, Account, AccountCatalog, AccountFact, AccountFacts, AccountLock, AccountLockService,
    LockError, LockOutcome,
};
use crate::database::{
    BindError, DatabaseBindError, DatabaseCommand, DatabaseOutcome, DropDatabaseCatalog,
    DropDatabaseFacts, DropDatabaseService, ForkDatabaseNames, ForkDatabaseService, ForkNameRules,
    ForkSubmission, RecycleDatabaseService,
};
use crate::ddl_wait::{
    wait_for_task, DdlTaskId, DdlTaskObserver, TaskCompletion, UnknownStatus, WaitOutcome,
    WaitPolicy,
};
use crate::task::{TaskCancellationService, TaskIdError, TaskIdentifier};
use crate::{ManagementBindError, ManagementCommand, ManagementError, MergeService};
use sql_parser::{AccountPrincipal, ForkDatabaseSyntax, Node};
use std::pin::Pin;
use std::time::Duration;

#[cxx::bridge(namespace = "oceanbase::sql::command")]
mod ffi {
    enum TaskWaitMode {
        Observe,
        SchemaChange,
        CancellableSchemaChange,
        RetryingChange,
    }

    enum TaskWaitStatus {
        InvalidTask,
        Pending,
        Completed,
        CompletedSilently,
        Retry,
        Interrupted,
        Standby,
        ShuttingDown,
    }

    struct TaskObservation {
        finished: bool,
        retryable: bool,
    }

    struct TaskWaitResult {
        status: TaskWaitStatus,
        session_error: i32,
    }

    struct AccountLookup<'a> {
        current: bool,
        name: &'a [u8],
        host: &'a [u8],
    }

    struct AccountCatalogEntry {
        service_code: i32,
        system: bool,
        current_name: Vec<u8>,
        current_host: Vec<u8>,
    }

    struct AccountCatalogSnapshot {
        actor_is_system: bool,
        entries: Vec<AccountCatalogEntry>,
    }

    struct AccountUpdateResult {
        adapter_error: i32,
        all_failed: bool,
        failed: Vec<i64>,
    }

    enum AccountLockStatus {
        Done,
        InternalError,
        ServiceError,
        EmptyName,
        SystemAccount,
        AccountFailure,
        InvalidFailureIndex,
    }

    struct AccountLockDiagnostic<'a> {
        status: AccountLockStatus,
        service_code: i32,
        detail: &'a [u8],
    }

    struct AccountLockResult {
        status: AccountLockStatus,
        service_code: i32,
        detail: Vec<u8>,
    }

    enum ManagementBindStatus {
        Bound,
        WrongStatement,
        EmptyTaskId,
        ManualIoCalibrationUnsupported,
    }

    enum ManagementStatus {
        ServiceResult,
        InvalidTaskId,
        TaskIdTooLong,
    }

    struct ManagementResult {
        status: ManagementStatus,
        service_code: i32,
    }

    struct DatabaseNameResult {
        code: i32,
        source: Vec<u8>,
        destination: Vec<u8>,
    }

    struct DatabaseDropFacts {
        code: i32,
        name: Vec<u8>,
        to_recyclebin: bool,
        server_collation: Vec<u8>,
    }

    struct DropResult {
        code: i32,
        affected_rows: i64,
    }

    struct CurrentDatabaseMatch {
        code: i32,
        matches: bool,
    }

    struct DatabaseExecution {
        code: i32,
        update_affected_rows: bool,
        affected_rows: i64,
    }

    struct ForkResult {
        code: i32,
        database_id: u64,
        first_task_id: i64,
    }

    struct ForkPrivilegeInput<'a> {
        source: &'a [u8],
        destination: &'a [u8],
        available: bool,
    }

    enum DatabaseBindStatus {
        Bound,
        WrongStatement,
        IdentifierTooLong,
        EmptyPurgeName,
        NameRulesError,
    }

    unsafe extern "C++" {
        include!("rust/sql-command/include/command_services.h");

        #[namespace = "oceanbase::sql::peg"]
        type Node = sql_parser::Node;

        #[namespace = "oceanbase::sql"]
        type ObExecContext;

        #[namespace = "oceanbase::sql"]
        type ObResolverParams;

        type DdlWaitAdapter;
        fn observe_ddl_task(
            ctx: Pin<&mut DdlWaitAdapter>,
            task_id: i64,
            retry_task: bool,
        ) -> TaskObservation;
        fn ddl_writes_blocked() -> bool;
        fn ddl_session_interruption(ctx: &DdlWaitAdapter) -> i32;
        fn request_ddl_cancel(ctx: &DdlWaitAdapter) -> bool;
        fn ddl_runtime_stopping(ctx: &DdlWaitAdapter) -> bool;
        fn pause_ddl_poll(interval_us: u64);

        fn read_account_catalog(
            ctx: &ObResolverParams,
            accounts: &[AccountLookup<'_>],
        ) -> AccountCatalogSnapshot;
        fn apply_account_lock(
            ctx: &ObExecContext,
            accounts: &[AccountLookup<'_>],
            locked: bool,
        ) -> AccountUpdateResult;

        fn suspend_merge(ctx: &ObExecContext) -> i32;
        fn resume_merge(ctx: &ObExecContext) -> i32;
        fn clear_merge_error(ctx: &ObExecContext) -> i32;
        fn cancel_task(ctx: &ObExecContext, id: &[u8]) -> i32;
        fn normalize_fork_databases(
            ctx: &ObResolverParams,
            source: &[u8],
            destination: &[u8],
        ) -> DatabaseNameResult;
        fn read_drop_database_facts(ctx: &ObResolverParams, name: &[u8]) -> DatabaseDropFacts;
        fn submit_drop_database(
            ctx: &ObExecContext,
            name: &[u8],
            if_exists: bool,
            to_recyclebin: bool,
            ddl_sql: &[u8],
        ) -> DropResult;
        fn drop_database_matches_current(ctx: &ObExecContext, name: &[u8]) -> CurrentDatabaseMatch;
        fn clear_current_database(ctx: &ObExecContext, collation: &[u8]) -> i32;
        fn submit_fork_database(
            ctx: &ObExecContext,
            source: &[u8],
            destination: &[u8],
            ddl_sql: &[u8],
        ) -> ForkResult;
        fn restore_recycled_database(
            ctx: &ObExecContext,
            source: &[u8],
            target: &[u8],
            ddl_sql: &[u8],
        ) -> i32;
        fn purge_recycled_database(ctx: &ObExecContext, database: &[u8], ddl_sql: &[u8]) -> i32;
    }

    extern "Rust" {
        fn wait_ddl_task(
            ctx: Pin<&mut DdlWaitAdapter>,
            task_id: i64,
            mode: TaskWaitMode,
            retry_at_executor: bool,
        ) -> TaskWaitResult;

        type AccountLockBinding;
        fn bind_account_lock(statement: &Node, ctx: &ObResolverParams) -> Box<AccountLockBinding>;
        // C++ consumes the diagnostic before moving or dropping the binding.
        unsafe fn diagnostic<'a>(self: &'a AccountLockBinding) -> AccountLockDiagnostic<'a>;
        fn execute_account_lock(
            self: &AccountLockBinding,
            ctx: &ObExecContext,
        ) -> AccountLockResult;

        type DatabaseBinding;
        fn bind_database(
            statement: &Node,
            max_name_len: usize,
            ctx: &ObResolverParams,
        ) -> Box<DatabaseBinding>;
        fn name_rules_error(self: &DatabaseBinding) -> i32;
        // Privilege checking uses these names while the resolved statement still owns the binding.
        unsafe fn fork_privileges<'a>(self: &'a DatabaseBinding) -> ForkPrivilegeInput<'a>;
        fn status(self: &DatabaseBinding) -> DatabaseBindStatus;
        fn rejected_name(self: &DatabaseBinding) -> &[u8];
        fn drop_name(self: &DatabaseBinding) -> &[u8];
        fn execute_database(
            self: &DatabaseBinding,
            ctx: &ObExecContext,
            ddl_sql: &[u8],
        ) -> DatabaseExecution;

        type ManagementBinding;
        fn bind_management(statement: &Node) -> Box<ManagementBinding>;
        fn status(self: &ManagementBinding) -> ManagementBindStatus;
        fn execute_management(
            self: &ManagementBinding,
            ctx: &ObExecContext,
            trace_capacity: usize,
        ) -> ManagementResult;
    }
}

const ERR_UNEXPECTED: i32 = -4016;

struct ManagementBinding(Result<Option<ManagementCommand>, ManagementBindError>);

fn bind_management(statement: &Node) -> Box<ManagementBinding> {
    Box::new(ManagementBinding(ManagementCommand::bind(statement)))
}

struct ManagementServiceAdapter<'a>(&'a ffi::ObExecContext);

impl MergeService for ManagementServiceAdapter<'_> {
    type Error = i32;

    fn suspend_merge(&mut self) -> Result<(), i32> {
        service_result(ffi::suspend_merge(self.0))
    }

    fn resume_merge(&mut self) -> Result<(), i32> {
        service_result(ffi::resume_merge(self.0))
    }

    fn clear_merge_error(&mut self) -> Result<(), i32> {
        service_result(ffi::clear_merge_error(self.0))
    }
}

impl TaskCancellationService for ManagementServiceAdapter<'_> {
    type Error = i32;

    fn cancel_task(&mut self, id: TaskIdentifier<'_>) -> Result<(), i32> {
        service_result(ffi::cancel_task(self.0, id.as_bytes()))
    }
}

fn service_result(code: i32) -> Result<(), i32> {
    if code == 0 {
        Ok(())
    } else {
        Err(code)
    }
}

impl ManagementBinding {
    fn status(&self) -> ffi::ManagementBindStatus {
        match self.0 {
            Ok(Some(_)) => ffi::ManagementBindStatus::Bound,
            Ok(None) => ffi::ManagementBindStatus::WrongStatement,
            Err(ManagementBindError::EmptyTaskId) => ffi::ManagementBindStatus::EmptyTaskId,
            Err(ManagementBindError::ManualIoCalibrationUnsupported) => {
                ffi::ManagementBindStatus::ManualIoCalibrationUnsupported
            }
        }
    }

    fn execute_management(
        &self,
        ctx: &ffi::ObExecContext,
        trace_capacity: usize,
    ) -> ffi::ManagementResult {
        use ffi::ManagementStatus;
        let result = match &self.0 {
            Ok(Some(command)) => {
                command.execute(&mut ManagementServiceAdapter(ctx), trace_capacity)
            }
            _ => Err(ManagementError::Service(ERR_UNEXPECTED)),
        };
        let (status, service_code) = match result {
            Ok(()) => (ManagementStatus::ServiceResult, 0),
            Err(ManagementError::Service(code)) => (ManagementStatus::ServiceResult, code),
            Err(ManagementError::TaskId(TaskIdError::Invalid)) => {
                (ManagementStatus::InvalidTaskId, 0)
            }
            Err(ManagementError::TaskId(TaskIdError::TooLong)) => {
                (ManagementStatus::TaskIdTooLong, 0)
            }
        };
        ffi::ManagementResult {
            status,
            service_code,
        }
    }
}

struct DatabaseBinding(Result<Option<DatabaseCommand>, DatabaseBindError<i32>>);

struct DatabaseCatalogAdapter<'a>(&'a ffi::ObResolverParams);

impl ForkNameRules for DatabaseCatalogAdapter<'_> {
    type Error = i32;

    fn normalize(&mut self, syntax: ForkDatabaseSyntax<'_>) -> Result<ForkDatabaseNames, i32> {
        let result = ffi::normalize_fork_databases(self.0, syntax.source, syntax.destination);
        service_result(result.code)?;
        Ok(ForkDatabaseNames {
            source: result.source.into_boxed_slice(),
            destination: result.destination.into_boxed_slice(),
        })
    }
}

impl DropDatabaseCatalog for DatabaseCatalogAdapter<'_> {
    type Error = i32;

    fn drop_facts(&mut self, name: &[u8]) -> Result<DropDatabaseFacts, i32> {
        let result = ffi::read_drop_database_facts(self.0, name);
        service_result(result.code)?;
        Ok(DropDatabaseFacts {
            name: result.name.into_boxed_slice(),
            to_recyclebin: result.to_recyclebin,
            server_collation: result.server_collation.into_boxed_slice(),
        })
    }
}

fn bind_database(
    statement: &Node,
    max_name_len: usize,
    ctx: &ffi::ObResolverParams,
) -> Box<DatabaseBinding> {
    Box::new(DatabaseBinding(DatabaseCommand::bind(
        statement,
        max_name_len,
        &mut DatabaseCatalogAdapter(ctx),
    )))
}

struct DatabaseServiceAdapter<'a> {
    ctx: &'a ffi::ObExecContext,
    ddl_sql: &'a [u8],
}

impl RecycleDatabaseService for DatabaseServiceAdapter<'_> {
    type Error = i32;

    fn restore_recycled_database(
        &mut self,
        source: &[u8],
        target: Option<&[u8]>,
    ) -> Result<(), i32> {
        service_result(ffi::restore_recycled_database(
            self.ctx,
            source,
            target.unwrap_or_default(),
            self.ddl_sql,
        ))
    }

    fn purge_recycled_database(&mut self, database: &[u8]) -> Result<(), i32> {
        service_result(ffi::purge_recycled_database(
            self.ctx,
            database,
            self.ddl_sql,
        ))
    }
}

impl ForkDatabaseService for DatabaseServiceAdapter<'_> {
    type Error = i32;

    fn submit_fork_database(&mut self, names: &ForkDatabaseNames) -> Result<ForkSubmission, i32> {
        let result =
            ffi::submit_fork_database(self.ctx, &names.source, &names.destination, self.ddl_sql);
        service_result(result.code)?;
        Ok(ForkSubmission {
            database_id: result.database_id,
            first_task: DdlTaskId::new(result.first_task_id),
        })
    }
}

impl DropDatabaseService for DatabaseServiceAdapter<'_> {
    type Error = i32;

    fn drop_database(
        &mut self,
        name: &[u8],
        if_exists: bool,
        to_recyclebin: bool,
    ) -> Result<i64, i32> {
        let result =
            ffi::submit_drop_database(self.ctx, name, if_exists, to_recyclebin, self.ddl_sql);
        service_result(result.code)?;
        Ok(result.affected_rows)
    }

    fn current_database_matches(&mut self, name: &[u8]) -> Result<bool, i32> {
        let result = ffi::drop_database_matches_current(self.ctx, name);
        service_result(result.code)?;
        Ok(result.matches)
    }

    fn clear_current_database(&mut self, server_collation: &[u8]) -> Result<(), i32> {
        service_result(ffi::clear_current_database(self.ctx, server_collation))
    }
}

impl DatabaseBinding {
    fn drop_name(&self) -> &[u8] {
        match &self.0 {
            Ok(Some(DatabaseCommand::Drop(command))) => command.name(),
            _ => &[],
        }
    }

    fn name_rules_error(&self) -> i32 {
        match self.0 {
            Err(DatabaseBindError::NameRules(code)) => code,
            _ => ERR_UNEXPECTED,
        }
    }

    fn fork_privileges(&self) -> ffi::ForkPrivilegeInput<'_> {
        match &self.0 {
            Ok(Some(DatabaseCommand::Fork(names))) => ffi::ForkPrivilegeInput {
                source: &names.source,
                destination: &names.destination,
                available: true,
            },
            _ => ffi::ForkPrivilegeInput {
                source: &[],
                destination: &[],
                available: false,
            },
        }
    }

    fn status(&self) -> ffi::DatabaseBindStatus {
        match self.0 {
            Ok(Some(_)) => ffi::DatabaseBindStatus::Bound,
            Ok(None) => ffi::DatabaseBindStatus::WrongStatement,
            Err(DatabaseBindError::Syntax(BindError::IdentifierTooLong { .. })) => {
                ffi::DatabaseBindStatus::IdentifierTooLong
            }
            Err(DatabaseBindError::Syntax(BindError::EmptyPurgeName)) => {
                ffi::DatabaseBindStatus::EmptyPurgeName
            }
            Err(DatabaseBindError::NameRules(_)) => ffi::DatabaseBindStatus::NameRulesError,
        }
    }

    fn rejected_name(&self) -> &[u8] {
        match &self.0 {
            Err(DatabaseBindError::Syntax(BindError::IdentifierTooLong { name, .. })) => name,
            _ => &[],
        }
    }

    fn execute_database(&self, ctx: &ffi::ObExecContext, ddl_sql: &[u8]) -> ffi::DatabaseExecution {
        let outcome = match &self.0 {
            Ok(Some(command)) => command.execute(&mut DatabaseServiceAdapter { ctx, ddl_sql }),
            _ => Err(ERR_UNEXPECTED),
        };
        let (code, affected_rows) = match outcome {
            Ok(DatabaseOutcome::Dropped(rows)) => (0, Some(rows)),
            Ok(_) => (0, None),
            Err(code) => (code, None),
        };
        ffi::DatabaseExecution {
            code,
            update_affected_rows: affected_rows.is_some(),
            affected_rows: affected_rows.unwrap_or_default(),
        }
    }
}

struct AccountCatalogAdapter<'a>(&'a ffi::ObResolverParams);

impl AccountCatalog for AccountCatalogAdapter<'_> {
    type Error = i32;

    fn read_accounts(
        &mut self,
        principals: &[AccountPrincipal<'_>],
    ) -> Result<AccountFacts<i32>, i32> {
        let lookups: Vec<_> = principals
            .iter()
            .map(|principal| match *principal {
                AccountPrincipal::Current => ffi::AccountLookup {
                    current: true,
                    name: &[],
                    host: &[],
                },
                AccountPrincipal::Named { name, host } => ffi::AccountLookup {
                    current: false,
                    name,
                    host: host.unwrap_or(account_lock::DEFAULT_HOST),
                },
            })
            .collect();
        let snapshot = ffi::read_account_catalog(self.0, &lookups);
        if snapshot.entries.len() != lookups.len() {
            return Err(ERR_UNEXPECTED);
        }
        let targets = snapshot
            .entries
            .into_iter()
            .zip(lookups)
            .map(|(entry, lookup)| {
                service_result(entry.service_code)?;
                let current = lookup.current.then(|| Account {
                    name: entry.current_name.into_boxed_slice(),
                    host: entry.current_host.into_boxed_slice(),
                });
                Ok(AccountFact {
                    current,
                    system: entry.system,
                })
            })
            .collect();
        Ok(AccountFacts {
            actor_is_system: snapshot.actor_is_system,
            targets,
        })
    }
}

struct AccountLockAdapter<'a>(&'a ffi::ObExecContext);

impl AccountLockService for AccountLockAdapter<'_> {
    type Error = i32;

    fn change_lock(
        &mut self,
        accounts: &[Account],
        locked: bool,
    ) -> Result<LockOutcome, Self::Error> {
        let accounts: Vec<_> = accounts
            .iter()
            .map(|account| ffi::AccountLookup {
                current: false,
                name: &account.name,
                host: &account.host,
            })
            .collect();
        let result = ffi::apply_account_lock(self.0, &accounts, locked);
        service_result(result.adapter_error)?;
        if result.all_failed {
            Ok(LockOutcome::AllFailed)
        } else {
            // An index that cannot fit in usize is invalid for any account list.
            Ok(LockOutcome::FailedAccounts(
                result
                    .failed
                    .iter()
                    .map(|&index| usize::try_from(index).unwrap_or(usize::MAX))
                    .collect(),
            ))
        }
    }
}

struct AccountLockBinding(Result<Option<AccountLock>, account_lock::BindError<i32>>);

fn bind_account_lock(statement: &Node, ctx: &ffi::ObResolverParams) -> Box<AccountLockBinding> {
    Box::new(AccountLockBinding(AccountLock::bind(
        statement,
        &mut AccountCatalogAdapter(ctx),
    )))
}

impl AccountLockBinding {
    fn diagnostic(&self) -> ffi::AccountLockDiagnostic<'_> {
        use account_lock::BindError;
        use ffi::AccountLockStatus as Status;
        let (status, service_code, detail) = match &self.0 {
            Ok(Some(_)) => (Status::Done, 0, &[][..]),
            Ok(None) | Err(BindError::MissingFacts) => (Status::InternalError, 0, &[][..]),
            Err(BindError::Catalog(code)) => (Status::ServiceError, *code, &[][..]),
            Err(BindError::EmptyName(host)) => (Status::EmptyName, 0, host.as_ref()),
            Err(BindError::SystemAccount) => (Status::SystemAccount, 0, &[][..]),
        };
        ffi::AccountLockDiagnostic {
            status,
            service_code,
            detail,
        }
    }

    fn execute_account_lock(&self, ctx: &ffi::ObExecContext) -> ffi::AccountLockResult {
        use ffi::AccountLockStatus as Status;
        let (status, service_code, detail) = match &self.0 {
            Ok(Some(request)) => match request.execute(&mut AccountLockAdapter(ctx)) {
                Ok(()) => (Status::Done, 0, Vec::new()),
                Err(LockError::Service(code)) => (Status::ServiceError, code, Vec::new()),
                Err(LockError::AccountFailure(message)) => (Status::AccountFailure, 0, message),
                Err(LockError::InvalidAccountIndex) => (Status::InvalidFailureIndex, 0, Vec::new()),
            },
            _ => (Status::InternalError, 0, Vec::new()),
        };
        ffi::AccountLockResult {
            status,
            service_code,
            detail,
        }
    }
}

struct TaskWaitAdapter<'a>(Pin<&'a mut ffi::DdlWaitAdapter>);

impl DdlTaskObserver for TaskWaitAdapter<'_> {
    // The C++ catalog adapter retains the row for formatting and forwarding
    // its diagnostic in the existing SQL protocol.
    type Completion = ();
    type Interruption = i32;

    fn observe(&mut self, task: DdlTaskId, policy: WaitPolicy) -> Option<TaskCompletion<()>> {
        let observation = ffi::observe_ddl_task(
            self.0.as_mut(),
            task.get(),
            matches!(policy, WaitPolicy::RetryingChange),
        );
        observation.finished.then_some(TaskCompletion {
            result: (),
            retryable: observation.retryable,
        })
    }

    fn write_blocked(&mut self) -> bool {
        ffi::ddl_writes_blocked()
    }

    fn session_interruption(&mut self) -> Option<i32> {
        service_result(ffi::ddl_session_interruption(&self.0)).err()
    }

    fn cancel(&mut self) -> bool {
        ffi::request_ddl_cancel(&self.0)
    }

    fn shutting_down(&mut self) -> bool {
        ffi::ddl_runtime_stopping(&self.0)
    }

    fn wait_for_update(&mut self, interval: Duration) {
        ffi::pause_ddl_poll(interval.as_micros() as u64);
    }
}

fn wait_ddl_task(
    ctx: Pin<&mut ffi::DdlWaitAdapter>,
    task_id: i64,
    mode: ffi::TaskWaitMode,
    retry_at_executor: bool,
) -> ffi::TaskWaitResult {
    use ffi::{TaskWaitMode as Mode, TaskWaitStatus as Status};
    let mut result = ffi::TaskWaitResult {
        status: Status::InvalidTask,
        session_error: 0,
    };
    let Some(task_id) = DdlTaskId::new(task_id) else {
        return result;
    };
    let policy = match mode {
        Mode::Observe => WaitPolicy::Observe,
        Mode::SchemaChange => WaitPolicy::SchemaChange {
            cancel_on_interrupt: false,
            retry_at_executor,
        },
        Mode::CancellableSchemaChange => WaitPolicy::SchemaChange {
            cancel_on_interrupt: true,
            retry_at_executor,
        },
        Mode::RetryingChange => WaitPolicy::RetryingChange,
        _ => return result,
    };
    result.status = match wait_for_task(task_id, policy, &mut TaskWaitAdapter(ctx)) {
        WaitOutcome::Pending => Status::Pending,
        WaitOutcome::Completed {
            forward_diagnostic: true,
            ..
        } => Status::Completed,
        WaitOutcome::Completed {
            forward_diagnostic: false,
            ..
        } => Status::CompletedSilently,
        WaitOutcome::Retry => Status::Retry,
        WaitOutcome::Interrupted(error) => {
            result.session_error = error;
            Status::Interrupted
        }
        WaitOutcome::Unknown(UnknownStatus::Standby) => Status::Standby,
        WaitOutcome::Unknown(UnknownStatus::ShuttingDown) => Status::ShuttingDown,
    };
    result
}
