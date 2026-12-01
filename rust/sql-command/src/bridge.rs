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

use crate::database_recycle::{BindError, DatabaseRecycleCommand, RecycleDatabaseService};
use crate::{ManagementCommand, MergeService};
use sql_parser::Node;

#[cxx::bridge(namespace = "oceanbase::sql::command")]
mod ffi {
    enum DatabaseBindStatus {
        Bound,
        WrongStatement,
        IdentifierTooLong,
        EmptyPurgeName,
    }

    unsafe extern "C++" {
        include!("rust/sql-command/include/command_services.h");

        #[namespace = "oceanbase::sql::peg"]
        type Node = sql_parser::Node;

        #[namespace = "oceanbase::sql"]
        type ObExecContext;

        fn suspend_merge(ctx: Pin<&mut ObExecContext>) -> i32;
        fn resume_merge(ctx: Pin<&mut ObExecContext>) -> i32;
        fn clear_merge_error(ctx: Pin<&mut ObExecContext>) -> i32;
        fn restore_recycled_database(
            ctx: &ObExecContext,
            source: &[u8],
            target: &[u8],
            ddl_sql: &[u8],
        ) -> i32;
        fn purge_recycled_database(ctx: &ObExecContext, database: &[u8], ddl_sql: &[u8]) -> i32;
    }

    extern "Rust" {
        type DatabaseBinding;
        fn bind_database_recycle(statement: &Node, max_name_len: usize) -> Box<DatabaseBinding>;
        fn status(self: &DatabaseBinding) -> DatabaseBindStatus;
        fn rejected_name(self: &DatabaseBinding) -> &[u8];
        fn execute_database(self: &DatabaseBinding, ctx: &ObExecContext, ddl_sql: &[u8]) -> i32;

        type ManagementBinding;
        fn bind_management(statement: &Node) -> Box<ManagementBinding>;
        fn is_bound(self: &ManagementBinding) -> bool;
        fn execute_management(self: &ManagementBinding, ctx: Pin<&mut ObExecContext>) -> i32;
    }
}

use std::pin::Pin;

const ERR_UNEXPECTED: i32 = -4016;

struct ManagementBinding(Option<ManagementCommand>);

fn bind_management(statement: &Node) -> Box<ManagementBinding> {
    Box::new(ManagementBinding(ManagementCommand::bind(statement)))
}

struct MergeServiceAdapter<'a>(Pin<&'a mut ffi::ObExecContext>);

impl MergeService for MergeServiceAdapter<'_> {
    type Error = i32;

    fn suspend_merge(&mut self) -> Result<(), i32> {
        service_result(ffi::suspend_merge(self.0.as_mut()))
    }

    fn resume_merge(&mut self) -> Result<(), i32> {
        service_result(ffi::resume_merge(self.0.as_mut()))
    }

    fn clear_merge_error(&mut self) -> Result<(), i32> {
        service_result(ffi::clear_merge_error(self.0.as_mut()))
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
    fn is_bound(&self) -> bool {
        self.0.is_some()
    }

    fn execute_management(&self, ctx: Pin<&mut ffi::ObExecContext>) -> i32 {
        match &self.0 {
            Some(command) => command
                .execute(&mut MergeServiceAdapter(ctx))
                .err()
                .unwrap_or(0),
            None => ERR_UNEXPECTED,
        }
    }
}

struct DatabaseBinding(Result<Option<DatabaseRecycleCommand>, BindError>);

fn bind_database_recycle(statement: &Node, max_name_len: usize) -> Box<DatabaseBinding> {
    Box::new(DatabaseBinding(DatabaseRecycleCommand::bind(
        statement,
        max_name_len,
    )))
}

struct RecycleDatabaseAdapter<'a> {
    ctx: &'a ffi::ObExecContext,
    ddl_sql: &'a [u8],
}

impl RecycleDatabaseService for RecycleDatabaseAdapter<'_> {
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

impl DatabaseBinding {
    fn status(&self) -> ffi::DatabaseBindStatus {
        match self.0 {
            Ok(Some(_)) => ffi::DatabaseBindStatus::Bound,
            Ok(None) => ffi::DatabaseBindStatus::WrongStatement,
            Err(BindError::IdentifierTooLong { .. }) => ffi::DatabaseBindStatus::IdentifierTooLong,
            Err(BindError::EmptyPurgeName) => ffi::DatabaseBindStatus::EmptyPurgeName,
        }
    }

    fn rejected_name(&self) -> &[u8] {
        match &self.0 {
            Err(BindError::IdentifierTooLong { name, .. }) => name,
            _ => &[],
        }
    }

    fn execute_database(&self, ctx: &ffi::ObExecContext, ddl_sql: &[u8]) -> i32 {
        match &self.0 {
            Ok(Some(command)) => command
                .execute(&mut RecycleDatabaseAdapter { ctx, ddl_sql })
                .err()
                .unwrap_or(0),
            _ => ERR_UNEXPECTED,
        }
    }
}
