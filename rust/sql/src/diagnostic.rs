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

use std::io;

use error::transaction::Failure;
use native_catalog::Error as Catalog;
use scalar::AssignmentIssue;
use sql_error::{Diagnostic, SqlState};

/// The client may already have received part of a frame.
#[derive(Debug, thiserror::Error)]
#[error("client output failed: {0}")]
pub struct OutputError(#[source] pub io::Error);

impl From<crate::statement::SyntaxError> for error::Error {
    fn from(error: crate::statement::SyntaxError) -> Self {
        let mut diagnostic = match error.kind {
            parser::ParseErrorKind::Syntax => {
                Diagnostic::error(SqlState::SYNTAX_ERROR, "syntax error")
            }
            parser::ParseErrorKind::StackLimit => Diagnostic::error(
                SqlState::PROGRAM_LIMIT_EXCEEDED,
                "parser stack limit exceeded",
            ),
        };
        diagnostic.position = error.position;
        diagnostic.into()
    }
}

pub(crate) fn unknown_table() -> error::Error {
    Diagnostic::error(SqlState::UNDEFINED_TABLE, "table does not exist").into()
}

pub(crate) fn unknown_variable() -> error::Error {
    Diagnostic::error(
        SqlState::UNDEFINED_OBJECT,
        "unknown configuration parameter",
    )
    .into()
}

pub(crate) fn configuration(error: io::Error) -> error::Error {
    if error.kind() == io::ErrorKind::InvalidInput {
        Diagnostic::error(SqlState::INVALID_PARAMETER_VALUE, error.to_string()).into()
    } else {
        error.into()
    }
}

impl From<crate::RowStoreError> for error::Error {
    fn from(error: crate::RowStoreError) -> Self {
        use crate::RowStoreError::*;
        match error {
            Unsupported => sql_error::unsupported(),
            InvalidRow => sql_error::invalid_row(),
            NotNull { .. } => Diagnostic::error(
                SqlState::NOT_NULL_VIOLATION,
                "null value in non-nullable column",
            )
            .into(),
            DuplicateKey { .. } => {
                Diagnostic::error(SqlState::UNIQUE_VIOLATION, "duplicate key").into()
            }
            RowTooLarge => Diagnostic::error(
                SqlState::PROGRAM_LIMIT_EXCEEDED,
                "row exceeds the storage size limit",
            )
            .into(),
            Engine(error) => error,
        }
    }
}

/// Called after retry and rollback. Only explicit transport failures escape
/// as connection errors. All other unrecognized details stay in server logs.
pub fn into_diagnostic(error: error::Error) -> Result<Diagnostic, io::Error> {
    let error = match error.downcast::<Diagnostic>() {
        Ok(diagnostic) => return Ok(diagnostic),
        Err(error) => error,
    };
    let error = match error.downcast::<OutputError>() {
        Ok(OutputError(output)) => return Err(output),
        Err(error) => error,
    };
    if let Some(reason) = error.downcast_ref::<scalar::ExecutionInterruption>() {
        return Ok(reason.diagnostic());
    }
    if let Some(assignment) = error.downcast_ref::<scalar::AssignmentDiagnostic>() {
        return Ok(assignment.diagnostic());
    }
    if let Some(failure) = engine::transaction_failure(&error) {
        if failure == Failure::CommitUnknown {
            tracing::error!(%error, "SQL commit outcome unknown");
        }
        return Ok(transaction(failure));
    }
    if let Some(catalog) = error.downcast_ref::<Catalog>() {
        let state = match catalog {
            Catalog::IndexExists | Catalog::TableExists => Some(SqlState::DUPLICATE_TABLE),
            Catalog::IndexNotFound => Some(SqlState::UNDEFINED_OBJECT),
            Catalog::TableNotFound => Some(SqlState::UNDEFINED_TABLE),
            Catalog::DatabaseExists => Some(SqlState::DUPLICATE_DATABASE),
            Catalog::DatabaseNotFound => Some(SqlState::INVALID_CATALOG_NAME),
            Catalog::InvalidCatalog | Catalog::Transaction(_) | Catalog::Tablet(_) => None,
        };
        if let Some(state) = state {
            return Ok(Diagnostic::error(state, catalog.to_string()));
        }
    }

    tracing::error!(%error, "SQL execution failed");
    if error.find::<error::resource::DiskFull>().is_some()
        || error
            .find::<io::Error>()
            .is_some_and(|e| e.kind() == io::ErrorKind::StorageFull)
    {
        return Ok(Diagnostic::error(
            SqlState::DISK_FULL,
            "no space left on device",
        ));
    }
    Ok(Diagnostic::error(
        SqlState::INTERNAL_ERROR,
        "internal error",
    ))
}

fn transaction(failure: Failure) -> Diagnostic {
    use Failure::*;
    let (state, message) = match failure {
        InvalidSavepoint => (
            SqlState::INVALID_SAVEPOINT_SPECIFICATION,
            "savepoint does not exist",
        ),
        ReadOnly => (
            SqlState::READ_ONLY_SQL_TRANSACTION,
            "transaction is read only",
        ),
        DuplicateKey { .. } => (SqlState::UNIQUE_VIOLATION, "duplicate key"),
        TimedOut => (SqlState::QUERY_CANCELED, "transaction timeout"),
        Conflict => (SqlState::LOCK_NOT_AVAILABLE, "row lock conflict"),
        StaleSchema | StaleWrite => (
            SqlState::SERIALIZATION_FAILURE,
            "transaction snapshot was invalidated",
        ),
        Deadlock => (SqlState::DEADLOCK_DETECTED, "deadlock detected"),
        CommitUnknown => (
            SqlState::STATEMENT_COMPLETION_UNKNOWN,
            "transaction commit outcome is unknown",
        ),
        RollbackRequired => (
            SqlState::IN_FAILED_SQL_TRANSACTION,
            "current transaction is aborted",
        ),
    };
    Diagnostic::error(state, message)
}

pub(crate) fn write_failure(
    error: crate::RowStoreError,
    table: &crate::Table,
    row: &[row_data::Value],
) -> error::Error {
    use crate::RowStoreError;
    let mut diagnostic = match error {
        RowStoreError::NotNull { slot } => {
            let column = String::from_utf8_lossy(&table.columns()[slot].name);
            let mut report = Diagnostic::error(
                    SqlState::NOT_NULL_VIOLATION,
                    format!(
                        "null value in column \"{column}\" of relation \"{}\" violates not-null constraint",
                        table.name
                    ),
                );
            report.column = Some(column.into_owned());
            report
        }
        RowStoreError::DuplicateKey { tablet } => {
            let (slot, constraint) = if tablet == table.identity().0 {
                // The catalog stores the primary key position, without a separate index name.
                (0, format!("{}_pkey", table.name))
            } else {
                let Some(index) = table.indexes().iter().find(|index| index.tablet == tablet)
                else {
                    return error.into();
                };
                let Some(slot) = table
                    .columns()
                    .iter()
                    .position(|column| column.id == index.column)
                else {
                    return error.into();
                };
                (slot, String::from_utf8_lossy(&index.name).into_owned())
            };
            let mut report = Diagnostic::error(
                SqlState::UNIQUE_VIOLATION,
                format!("duplicate key value violates unique constraint \"{constraint}\""),
            );
            report.constraint = Some(constraint);
            if let Some(row_data::Value::Signed(value)) = row.get(slot) {
                let column = String::from_utf8_lossy(&table.columns()[slot].name);
                report.detail = Some(format!("Key ({column})=({value}) already exists."));
            }
            report
        }
        other => return other.into(),
    };
    diagnostic.schema = Some("public".into());
    diagnostic.table = Some(table.name.to_string());
    diagnostic.into()
}

pub(crate) fn duplicate_index(table: &crate::Table, name: &[u8]) -> error::Error {
    let constraint = String::from_utf8_lossy(name);
    let mut diagnostic = Diagnostic::error(
        SqlState::UNIQUE_VIOLATION,
        format!("could not create unique index \"{constraint}\""),
    );
    diagnostic.schema = Some("public".into());
    diagnostic.table = Some(table.name.to_string());
    diagnostic.constraint = Some(constraint.into_owned());
    diagnostic.into()
}

pub(crate) fn with_assignment_target(error: error::Error, table: &crate::Table) -> error::Error {
    use sql_types::column::ScalarType;
    let Some(assignment) = error.downcast_ref::<scalar::AssignmentDiagnostic>() else {
        return error;
    };
    let Some(column) = table
        .columns()
        .iter()
        .find(|c| c.id == assignment.site.column)
    else {
        return error;
    };
    let mut diagnostic = assignment.diagnostic();
    diagnostic.table = Some(table.name.to_string());
    diagnostic.column = Some(String::from_utf8_lossy(&column.name).into_owned());
    if assignment.issue == AssignmentIssue::TooLong && column.ty.length_in_characters {
        let ty = match column.ty.scalar {
            ScalarType::Varchar => Some("character varying"),
            ScalarType::Character => Some("character"),
            _ => None,
        };
        if let Some(ty) = ty {
            diagnostic.message = format!("value too long for type {ty}({})", column.ty.length);
        }
    }
    diagnostic.into()
}
