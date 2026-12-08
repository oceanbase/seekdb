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

use sql_engine::SessionCommand;

use super::{execution_error, reply, variable_error, Code, NativeConnection, NativeTextResult, Reply};
use super::transactions::commit_open_connection;

impl NativeConnection {
    pub(super) fn session_command(
        &mut self, command: SessionCommand<'_>, out: &mut NativeTextResult, mysql_port: impl Fn() -> u16,
    ) -> Reply {
        match command {
            SessionCommand::SetNames { charset, collation } => {
                // Admission pins the native connection's UTF-8 profile.
                if charset.eq_ignore_ascii_case(b"utf8mb4")
                    && collation.is_none_or(|name| name.eq_ignore_ascii_case(b"utf8mb4_general_ci"))
                {
                    reply(Code::Ok)
                } else {
                    reply(Code::Unsupported)
                }
            }
            SessionCommand::SetVariable(Some(assignment)) => {
                let next = match self.variables.change(assignment, self.defaults) {
                    Ok(next) => next,
                    Err(error) => return variable_error(error),
                };
                if !self.variables.autocommit && next.autocommit {
                    if let Some(transaction) = self.transaction.take() {
                        if let Err(error) = commit_open_connection(transaction, self.closed.as_deref()) {
                            return execution_error(error);
                        }
                    }
                }
                self.variables = next;
                reply(Code::Ok)
            }
            SessionCommand::SetVariable(None) => reply(Code::Unsupported),
            SessionCommand::ReadVariables(projections) => match self.variables.project(projections, mysql_port) {
                Ok(result) => {
                    *out = result;
                    reply(Code::Ok)
                }
                Err(error) => variable_error(error),
            },
        }
    }
}
