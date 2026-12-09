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

use sql_engine::{SessionCommand, ShowWarnings};
use crate::native_bridge::ffi::{NativeColumnType, NativePointColumn, NativeTextCell, NativeTextColumn, NativeTextRow};

use super::{execution_error, reply, variable_error, Code, NativeConnection, NativeTextResult, Reply};
use super::transactions::commit_open_connection;

impl NativeConnection {
    pub(super) fn show_warnings(&self, show: ShowWarnings) -> NativeTextResult {
        let column = |name: &[u8], kind, size| NativeTextColumn {
            field: NativePointColumn {
                database: Vec::new(),
                table: Vec::new(),
                original_table: Vec::new(),
                name: name.to_vec(),
                original_name: Vec::new(),
                size,
                nullable: false,
            },
            kind,
            is_unsigned: false, collation: 0, decimals: 0,
        };
        let cell = |bytes: Vec<u8>| NativeTextCell { bytes, is_null: false };
        match show {
            ShowWarnings::Count => NativeTextResult {
                columns: vec![column(b"@@session.warning_count", NativeColumnType::Signed64, 20)],
                rows: vec![NativeTextRow { cells: vec![cell(self.warnings.len().to_string().into_bytes())] }],
            },
            ShowWarnings::Rows { offset, count } => NativeTextResult {
                columns: vec![
                    column(b"Level", NativeColumnType::Utf8mb4GeneralCi, 28),
                    column(b"Code", NativeColumnType::Signed32, 11),
                    column(b"Message", NativeColumnType::Utf8mb4GeneralCi, 2048),
                ],
                rows: self.warnings.iter()
                    .skip(usize::try_from(offset).unwrap_or(usize::MAX))
                    .take(usize::try_from(count).unwrap_or(usize::MAX))
                    .map(|warning| NativeTextRow { cells: vec![
                        cell(warning.level.to_vec()), cell(warning.code.to_string().into_bytes()), cell(warning.message.clone()),
                    ] })
                    .collect(),
            },
        }
    }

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
            SessionCommand::SetGlobalVariables(_) | SessionCommand::ShowVariables { .. } |
            SessionCommand::SetVariable(None) | SessionCommand::Savepoint(_) | SessionCommand::SetTransaction(_) |
            SessionCommand::UseDatabase(_) => reply(Code::Unsupported),
            SessionCommand::ShowWarnings(show) => {
                *out = self.show_warnings(show);
                reply(Code::Ok)
            }
            SessionCommand::ReadVariables { projections, has_row } => match self.variables.project(projections, has_row, mysql_port) {
                Ok(result) => {
                    *out = result;
                    reply(Code::Ok)
                }
                Err(error) => variable_error(error),
            },
        }
    }
}
