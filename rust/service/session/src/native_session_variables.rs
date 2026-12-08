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

use parser::{
    expression, setting_assignments, setting_scope, setting_target_value, LiteralKind, Node,
    NodeKind, VariableScope,
};
use table_access::{catalog::committed_schema_version, read_transaction, CatalogTable, Error, ReadStatement};

use catalog_metadata::revision::{Revision, StoredValue};
use crate::native_bridge::ffi::{
    NativeColumnType, NativePointColumn, NativeTextCell, NativeTextColumn, NativeTextResult,
    NativeTextRow,
};

pub const MYSQL_COMPATIBILITY_VERSION: &[u8] = b"5.7.25";

#[derive(Clone, Copy)]
pub(crate) struct SessionVariables {
    pub(crate) autocommit: bool,
    query_timeout_us: i64,
}

/// The immutable defaults shared by the MySQL greeting and new sessions.
#[derive(Clone, Copy, Default)]
pub struct SessionDefaults(SessionVariables);

impl SessionDefaults {
    pub fn autocommit(self) -> bool {
        self.0.autocommit
    }

    pub(crate) fn variables(self) -> SessionVariables {
        self.0
    }
}

/// Per-launch overrides for the variables the native SQL service owns.
#[derive(Default)]
pub struct SessionOverrides {
    autocommit: Option<i64>,
    query_timeout: Option<i64>,
}

impl SessionOverrides {
    pub fn set(&mut self, name: &str, value: &str) -> Result<bool, String> {
        let Ok(variable) = Variable::named(name.as_bytes()) else {
            return Ok(false);
        };
        let value = variable
            .parse_text(value)
            .map_err(|_| format!("invalid value for --variable {name}"))?;
        let slot = match variable {
            Variable::Autocommit => &mut self.autocommit,
            Variable::QueryTimeout => &mut self.query_timeout,
        };
        *slot = Some(value);
        Ok(true)
    }

    pub fn load(self) -> Result<SessionDefaults, Error> {
        read_transaction(|statement| {
            let version = committed_schema_version(statement)?;
            let mut variables = SessionVariables::default();
            for (variable, name, override_value) in [
                (Variable::Autocommit, &b"autocommit"[..], self.autocommit),
                (Variable::QueryTimeout, &b"ob_query_timeout"[..], self.query_timeout),
            ] {
                let value = match override_value {
                    Some(value) => value,
                    None => {
                        match system_variable_at(statement, version, name, |value| {
                            std::str::from_utf8(value).ok()
                                .and_then(|value| variable.parse_text(value).ok())
                        })? {
                            Some(StoredValue::Value(value)) => value,
                            Some(StoredValue::Invalid) => return Err(Error::Unexpected),
                            None | Some(StoredValue::Deleted) => variable.read(variables),
                        }
                    }
                };
                variable.write(&mut variables, value);
            }
            Ok(SessionDefaults(variables))
        })
    }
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

    fn parse_value(self, value: &Node, defaults: SessionDefaults) -> Result<i64, VariableError> {
        if value.kind() == NodeKind::Default {
            return Ok(self.read(defaults.variables()));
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
        self.check_value(integer)
    }

    fn parse_text(self, value: &str) -> Result<i64, VariableError> {
        if matches!(self, Self::Autocommit) {
            if value.eq_ignore_ascii_case("on") {
                return Ok(1);
            }
            if value.eq_ignore_ascii_case("off") {
                return Ok(0);
            }
        }
        self.check_value(value.parse().map_err(|_| VariableError::Invalid)?)
    }

    fn check_value(self, integer: i64) -> Result<i64, VariableError> {
        match self {
            Self::Autocommit if matches!(integer, 0 | 1) => Ok(integer),
            Self::QueryTimeout if integer > 0 => Ok(integer),
            _ => Err(VariableError::Invalid),
        }
    }

    fn write(self, variables: &mut SessionVariables, value: i64) {
        match self {
            Self::Autocommit => variables.autocommit = value != 0,
            Self::QueryTimeout => variables.query_timeout_us = value,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum VariableError {
    Unsupported,
    Unknown,
    Invalid,
    Engine(i32),
}

impl SessionVariables {
    pub(crate) fn timeout(self, transport_limit_us: u64) -> Duration {
        Duration::from_micros((self.query_timeout_us as u64).min(transport_limit_us))
    }

    pub(crate) fn change(self, root: &Node, defaults: SessionDefaults) -> Result<Self, VariableError> {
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
        let value = variable.parse_value(value, defaults)?;
        let mut next = self;
        variable.write(&mut next, value);
        Ok(next)
    }

    /// Recognize standalone projections backed by session or instance settings.
    pub(crate) fn project(
        self,
        root: &Node,
        sql: &[u8],
        mysql_port: impl Fn() -> u16,
    ) -> Option<Result<NativeTextResult, VariableError>> {
        let query = root.as_query()?;
        if !query.has_only_projection_source_filter_limit()
            || !query.sources().is_empty()
            || query.filter().is_some()
        {
            return None;
        }
        if !query
            .projections()
            .any(|projection| {
                let expression = projection.expression();
                expression.kind() == NodeKind::SystemVariable || is_mysql_port(expression)
            })
        {
            return None;
        }
        Some((|| {
            let has_row = if let Some(limit) = query.limit() {
                limit_value(limit.count)? != 0
                    && limit.offset.map(limit_value).transpose()?.unwrap_or_default() == 0
            } else {
                true
            };
            let mut out = NativeTextResult::default();
            let mut row = NativeTextRow {
                cells: Vec::with_capacity(query.projections().len()),
            };
            for projection in query.projections() {
                let expression = projection.expression();
                let (bytes, kind, size) = if is_mysql_port(expression) {
                    integer_result(i64::from(mysql_port()))
                } else {
                    if expression.kind() != NodeKind::SystemVariable {
                        return Err(VariableError::Unsupported);
                    }
                    let name = expression::variable_name(expression).as_bytes();
                    if name.eq_ignore_ascii_case(b"version_comment") {
                        text_result(version_comment()?)
                    } else if name.eq_ignore_ascii_case(b"version") {
                        text_result(MYSQL_COMPATIBILITY_VERSION.to_vec())
                    } else {
                        if expression::variable_scope(expression) == VariableScope::Global {
                            return Err(VariableError::Unsupported);
                        }
                        integer_result(Variable::named(name)?.read(self))
                    }
                };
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
                        size,
                        nullable: false,
                    },
                    kind,
                    is_unsigned: false,
                });
                row.cells.push(NativeTextCell {
                    bytes,
                    is_null: false,
                });
            }
            if has_row {
                out.rows.push(row);
            }
            Ok(out)
        })())
    }
}


fn limit_value(node: &Node) -> Result<u64, VariableError> {
    node.literal()
        .filter(|literal| matches!(literal.kind, LiteralKind::Integer | LiteralKind::Unsigned))
        .map(|literal| literal.integer)
        .ok_or(VariableError::Unsupported)
}

fn integer_result(value: i64) -> (Vec<u8>, NativeColumnType, u32) {
    (value.to_string().into_bytes(), NativeColumnType::Signed64, 20)
}

fn text_result(value: Vec<u8>) -> (Vec<u8>, NativeColumnType, u32) {
    let size = u32::try_from(value.len()).unwrap_or(u32::MAX);
    (value, NativeColumnType::Utf8mb4GeneralCi, size)
}

fn version_comment() -> Result<Vec<u8>, VariableError> {
    read_transaction(|statement| {
        let version = committed_schema_version(statement)?;
        match system_variable_at(statement, version, b"version_comment", |value| Some(value.to_vec()))? {
            Some(StoredValue::Value(value)) => Ok(value),
            _ => Err(Error::Unexpected),
        }
    })
    .map_err(|error| VariableError::Engine(error.code()))
}

pub(crate) fn system_variable_at<T>(
    statement: &ReadStatement<'_>,
    version: i64,
    name: &[u8],
    decode: impl Fn(&[u8]) -> Option<T>,
) -> Result<Option<StoredValue<T>>, Error> {
    let mut visible = Revision::default();
    statement.scan_text_prefix(
        CatalogTable::SystemVariableHistory,
        name,
        &["name", "schema_version", "is_deleted", "value"],
        |row| {
            let stored_name = row.bytes(0)?.ok_or(Error::NullValue)?;
            let revision = row.integer(1)?.ok_or(Error::NullValue)?;
            if !stored_name.eq_ignore_ascii_case(name) || revision < 0 || revision > version {
                return Ok(());
            }
            let deleted = row.integer(2)?.ok_or(Error::NullValue)? != 0;
            let value = row.bytes(3)?;
            visible.observe(revision, || {
                if deleted {
                    StoredValue::Deleted
                } else {
                    value.and_then(&decode).map_or(StoredValue::Invalid, StoredValue::Value)
                }
            });
            Ok(())
        },
    )?;
    Ok(visible.value())
}

fn is_mysql_port(expression: &Node) -> bool {
    expression.unqualified_function()
        .is_some_and(|(name, args)| name.eq_ignore_ascii_case("mysql_port") && args.is_empty())
}
