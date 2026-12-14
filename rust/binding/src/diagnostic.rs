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

//! Client diagnostics shared by binding rules.
use sql_error::{Diagnostic, SqlState};

pub(crate) fn undefined_table(name: &[u8]) -> error::Error {
    Diagnostic::error(
        SqlState::UNDEFINED_TABLE,
        format!(
            "relation \"{}\" does not exist",
            String::from_utf8_lossy(name)
        ),
    )
    .into()
}

pub(crate) fn duplicate_column(name: &[u8]) -> error::Error {
    Diagnostic::error(
        SqlState::DUPLICATE_COLUMN,
        format!(
            "column \"{}\" specified more than once",
            String::from_utf8_lossy(name)
        ),
    )
    .into()
}

pub(crate) fn duplicate_table(name: &[u8]) -> error::Error {
    Diagnostic::error(
        SqlState::DUPLICATE_ALIAS,
        format!(
            "table name \"{}\" specified more than once",
            String::from_utf8_lossy(name)
        ),
    )
    .into()
}

pub(crate) fn insert_width(targets: usize, expressions: usize) -> error::Error {
    let message = if targets > expressions {
        "INSERT has more target columns than expressions"
    } else {
        "INSERT has more expressions than target columns"
    };
    Diagnostic::error(SqlState::SYNTAX_ERROR, message).into()
}

pub(crate) fn invalid_span() -> error::Error {
    Diagnostic::error(SqlState::INTERNAL_ERROR, "internal error")
        .with_log_detail("expression span is outside the SQL source")
        .into()
}

pub(crate) fn invalid_recursion(message: &'static str) -> error::Error {
    Diagnostic::error(SqlState::INVALID_RECURSION, message).into()
}

pub(crate) fn collation() -> error::Error {
    Diagnostic::error(SqlState::COLLATION_MISMATCH, "collation mismatch").into()
}

pub(crate) fn no_database() -> error::Error {
    Diagnostic::error(SqlState::INVALID_CATALOG_NAME, "no database selected").into()
}

pub(crate) fn values_width() -> error::Error {
    Diagnostic::error(
        SqlState::SYNTAX_ERROR,
        "VALUES row has the wrong number of columns",
    )
    .into()
}

pub(crate) fn query_width() -> error::Error {
    Diagnostic::error(
        SqlState::SYNTAX_ERROR,
        "query has the wrong number of columns",
    )
    .into()
}

pub(crate) fn generated_column(table: &[u8], column: &[u8]) -> error::Error {
    let mut report = Diagnostic::error(
        SqlState::GENERATED_ALWAYS,
        "cannot insert a non-DEFAULT value into a generated column",
    );
    report.table = Some(String::from_utf8_lossy(table).into_owned());
    report.column = Some(String::from_utf8_lossy(column).into_owned());
    report.into()
}

pub(crate) fn grouping() -> error::Error {
    Diagnostic::error(
        SqlState::GROUPING_ERROR,
        "invalid use of aggregate or grouping expression",
    )
    .into()
}

pub(crate) fn window(message: impl Into<String>) -> error::Error {
    Diagnostic::error(SqlState::WINDOWING_ERROR, message).into()
}

pub(crate) fn unsupported_relation(name: &[u8], message: &'static str) -> error::Error {
    let mut report = Diagnostic::error(SqlState::FEATURE_NOT_SUPPORTED, message);
    report.table = Some(String::from_utf8_lossy(name).into_owned());
    report.into()
}
