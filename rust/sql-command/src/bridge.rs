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

use crate::{ManagementCommand, MergeService};
use sql_parser::Node;

#[cxx::bridge(namespace = "oceanbase::sql::command")]
mod ffi {
    unsafe extern "C++" {
        include!("rust/sql-command/include/command_services.h");

        #[namespace = "oceanbase::sql::peg"]
        type Node = sql_parser::Node;

        #[namespace = "oceanbase::sql"]
        type ObExecContext;

        fn suspend_merge(ctx: Pin<&mut ObExecContext>) -> i32;
        fn resume_merge(ctx: Pin<&mut ObExecContext>) -> i32;
        fn clear_merge_error(ctx: Pin<&mut ObExecContext>) -> i32;
    }

    extern "Rust" {
        type ManagementBinding;
        fn bind_management(statement: &Node) -> Box<ManagementBinding>;
        fn is_bound(self: &ManagementBinding) -> bool;
        fn execute_management(self: &ManagementBinding, ctx: Pin<&mut ObExecContext>) -> i32;
    }
}

use std::pin::Pin;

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
        const ERR_UNEXPECTED: i32 = -4016;
        match &self.0 {
            Some(command) => command
                .execute(&mut MergeServiceAdapter(ctx))
                .err()
                .unwrap_or(0),
            None => ERR_UNEXPECTED,
        }
    }
}
