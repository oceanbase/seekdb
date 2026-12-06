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

use std::time::Duration;

use sql_parser::{
    expression, setting_assignments, setting_scope, setting_target_value, LiteralKind, Node,
    NodeKind, VariableScope,
};

use crate::native_bridge::ffi::{
    NativeColumnType, NativePointColumn, NativeTextCell, NativeTextColumn, NativeTextResult,
    NativeTextRow,
};

#[derive(Clone, Copy)]
pub(crate) struct SessionVariables {
    pub(crate) autocommit: bool,
    query_timeout_us: i64,
}

impl Default for SessionVariables {
    fn default() -> Self {
        Self {
            autocommit: true,
            query_timeout_us: 10_000_000,
        }
    }
}

#[derive(Clone, Copy)]
enum Variable {
    Autocommit,
    QueryTimeout,
}

impl Variable {
    fn named(name: &[u8]) -> Result<Self, VariableError> {
        if name.eq_ignore_ascii_case(b"autocommit") {
            Ok(Self::Autocommit)
        } else if name.eq_ignore_ascii_case(b"ob_query_timeout") {
            Ok(Self::QueryTimeout)
        } else {
            Err(VariableError::Unknown)
        }
    }

    fn read(self, session: SessionVariables) -> i64 {
        match self {
            Self::Autocommit => i64::from(session.autocommit),
            Self::QueryTimeout => session.query_timeout_us,
        }
    }

    fn parse_value(self, value: &Node) -> Result<i64, VariableError> {
        if value.kind() == NodeKind::Default {
            return Ok(self.read(SessionVariables::default()));
        }
        let literal = value.literal().ok_or(VariableError::Invalid)?;
        let integer = match literal.kind {
            LiteralKind::Integer | LiteralKind::Unsigned | LiteralKind::Boolean => {
                i64::try_from(literal.integer).map_err(|_| VariableError::Invalid)?
            }
            LiteralKind::String if matches!(self, Self::Autocommit) => match literal.text {
                name if name.eq_ignore_ascii_case(b"on") || name == b"1" => 1,
                name if name.eq_ignore_ascii_case(b"off") || name == b"0" => 0,
                _ => return Err(VariableError::Invalid),
            },
            _ => return Err(VariableError::Invalid),
        };
        match self {
            Self::Autocommit if matches!(integer, 0 | 1) => Ok(integer),
            Self::QueryTimeout if integer > 0 => Ok(integer),
            _ => Err(VariableError::Invalid),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum VariableError {
    Unsupported,
    Unknown,
    Invalid,
}

impl SessionVariables {
    pub(crate) fn timeout(self, transport_limit_us: u64) -> Duration {
        Duration::from_micros((self.query_timeout_us as u64).min(transport_limit_us))
    }

    pub(crate) fn change(self, root: &Node) -> Result<Self, VariableError> {
        let [assignment] = setting_assignments(root) else {
            return Err(VariableError::Unsupported);
        };
        let (target, value) = setting_target_value(assignment).ok_or(VariableError::Unsupported)?;
        if setting_scope(assignment) == VariableScope::Global
            || target.kind() == NodeKind::UserVariable
        {
            return Err(VariableError::Unsupported);
        }
        let variable = Variable::named(target.as_text())?;
        let value = variable.parse_value(value)?;
        let mut next = self;
        match variable {
            Variable::Autocommit => next.autocommit = value != 0,
            Variable::QueryTimeout => next.query_timeout_us = value,
        }
        Ok(next)
    }

    /// Recognize standalone system-variable projections.
    pub(crate) fn project(
        self,
        root: &Node,
        sql: &[u8],
    ) -> Option<Result<NativeTextResult, VariableError>> {
        let query = root.as_query()?;
        if !query.has_only_projection_source_filter()
            || !query.sources().is_empty()
            || query.filter().is_some()
        {
            return None;
        }
        if !query
            .projections()
            .any(|projection| projection.expression().kind() == NodeKind::SystemVariable)
        {
            return None;
        }
        Some((|| {
            let mut out = NativeTextResult::default();
            let mut row = NativeTextRow {
                cells: Vec::with_capacity(query.projections().len()),
            };
            for projection in query.projections() {
                let expression = projection.expression();
                if expression.kind() != NodeKind::SystemVariable
                    || expression::variable_scope(expression) == VariableScope::Global
                {
                    return Err(VariableError::Unsupported);
                }
                let variable = Variable::named(expression::variable_name(expression).as_bytes())?;
                let span = expression.span();
                let name = match projection.alias() {
                    Some(alias) => alias.as_text(),
                    None => sql
                        .get(span.start..span.end)
                        .ok_or(VariableError::Invalid)?,
                };
                out.columns.push(NativeTextColumn {
                    field: NativePointColumn {
                        database: Vec::new(),
                        table: Vec::new(),
                        original_table: Vec::new(),
                        name: name.to_vec(),
                        original_name: Vec::new(),
                        size: 20,
                        nullable: false,
                    },
                    kind: NativeColumnType::Signed64,
                    is_unsigned: false,
                });
                row.cells.push(NativeTextCell {
                    bytes: variable.read(self).to_string().into_bytes(),
                    is_null: false,
                });
            }
            out.rows.push(row);
            Ok(out)
        })())
    }
}
