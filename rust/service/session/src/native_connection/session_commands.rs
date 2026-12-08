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

use super::{execution_error, reply, variable_error, Code, NativeConnection, NativeTextResult, Reply};
use super::transactions::commit_open_connection;
use parser::{Node, NodeKind};

impl NativeConnection {
    pub(super) fn session_command(
        &mut self, root: &Node, sql: &[u8], out: &mut NativeTextResult, mysql_port: impl Fn() -> u16,
    ) -> Option<Reply> {
        if let Some((charset, collation)) = parser::set_names(root) {
            // Admission pins the native connection's UTF-8 profile. Only a
            // declaration of that same profile is supported here.
            return Some(if charset.eq_ignore_ascii_case(b"utf8mb4")
                && collation.is_none_or(|name| name.eq_ignore_ascii_case(b"utf8mb4_general_ci"))
            {
                reply(Code::Ok)
            } else {
                reply(Code::Unsupported)
            });
        }
        if root.kind() == NodeKind::VariableSet {
            let next = match self.variables.change(root, self.defaults) {
                Ok(next) => next,
                Err(error) => return Some(variable_error(error)),
            };
            if !self.variables.autocommit && next.autocommit {
                if let Some(transaction) = self.transaction.take() {
                    if let Err(error) = commit_open_connection(transaction, self.closed.as_deref()) {
                        return Some(execution_error(error));
                    }
                }
            }
            self.variables = next;
            return Some(reply(Code::Ok));
        }
        if let Some(result) = self.variables.project(root, sql, mysql_port) {
            return Some(match result {
                Ok(result) => {
                    *out = result;
                    reply(Code::Ok)
                }
                Err(error) => variable_error(error),
            });
        }
        None
    }
}
