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

use ::catalog::Error as Catalog;
use error::transaction::Failure;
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

pub(crate) fn unknown_column() -> error::Error {
    Diagnostic::error(SqlState::UNDEFINED_COLUMN, "column does not exist").into()
}

pub(crate) fn duplicate_column() -> error::Error {
    Diagnostic::error(SqlState::DUPLICATE_COLUMN, "column already exists").into()
}

pub(crate) fn invalid_definition() -> error::Error {
    Diagnostic::error(
        SqlState::INVALID_TABLE_DEFINITION,
        "invalid table definition",
    )
    .into()
}

pub(crate) fn no_transaction() -> error::Error {
    Diagnostic::error(
        SqlState::NO_ACTIVE_SQL_TRANSACTION,
        "no transaction is in progress",
    )
    .into()
}

pub(crate) fn missing_relation(name: &str) -> error::Error {
    Diagnostic::error(
        SqlState::UNDEFINED_TABLE,
        format!("relation \"{name}\" does not exist"),
    )
    .into()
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

fn row_failure(error: crate::RowStoreError) -> Result<Diagnostic, error::Error> {
    use crate::RowStoreError::*;
    let state = match error {
        Unsupported => SqlState::FEATURE_NOT_SUPPORTED,
        UnknownColumn => SqlState::UNDEFINED_COLUMN,
        InvalidRow => SqlState::DATA_EXCEPTION,
        NumericOverflow => SqlState::NUMERIC_VALUE_OUT_OF_RANGE,
        NotNull { .. } | NotNullViolation => SqlState::NOT_NULL_VIOLATION,
        DuplicateKey { .. } => SqlState::UNIQUE_VIOLATION,
        RowTooLarge => SqlState::PROGRAM_LIMIT_EXCEEDED,
        Engine(cause) => return Err(cause),
    };
    Ok(Diagnostic::error(state, error.to_string()))
}

/// Called after retry and rollback. Only explicit transport failures escape
/// as connection errors. All other unrecognized details stay in server logs.
pub fn into_diagnostic(error: error::Error) -> Result<Diagnostic, io::Error> {
    let error = match error.downcast::<crate::RowStoreError>() {
        Ok(row) => match row_failure(row) {
            Ok(report) => return Ok(report),
            Err(cause) => cause,
        },
        Err(error) => error,
    };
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
        let report = transaction(failure);
        return Ok(if failure == Failure::CommitUnknown {
            report.with_log_detail(error.to_string())
        } else {
            report
        });
    }
    if let Some(catalog) = error.downcast_ref::<Catalog>() {
        let state = match catalog {
            Catalog::IndexExists | Catalog::TableExists => Some(SqlState::DUPLICATE_TABLE),
            Catalog::IndexNotFound => Some(SqlState::UNDEFINED_OBJECT),
            Catalog::TableNotFound => Some(SqlState::UNDEFINED_TABLE),
            Catalog::DatabaseExists => Some(SqlState::DUPLICATE_DATABASE),
            Catalog::DatabaseNotFound => Some(SqlState::INVALID_CATALOG_NAME),
            Catalog::IdExhausted => Some(SqlState::PROGRAM_LIMIT_EXCEEDED),
            Catalog::SchemaExists => Some(SqlState::DUPLICATE_SCHEMA),
            Catalog::SchemaNotFound => Some(SqlState::INVALID_SCHEMA_NAME),
            Catalog::ProtectedSchema
            | Catalog::ProtectedCatalog
            | Catalog::InsufficientPrivilege => Some(SqlState::INSUFFICIENT_PRIVILEGE),
            Catalog::DuplicateRole => Some(SqlState::DUPLICATE_OBJECT),
            Catalog::UndefinedRole | Catalog::UndefinedObject => Some(SqlState::UNDEFINED_OBJECT),
            Catalog::AttributeNotFound => Some(SqlState::UNDEFINED_COLUMN),
            Catalog::DependentObjects | Catalog::DependentPrivileges => {
                Some(SqlState::DEPENDENT_OBJECTS_STILL_EXIST)
            }
            Catalog::ConstraintNotFound => Some(SqlState::UNDEFINED_OBJECT),
            Catalog::MultiplePrimaryKeys | Catalog::RequiredByPrimaryKey => {
                Some(SqlState::INVALID_TABLE_DEFINITION)
            }
            Catalog::ConstraintExists | Catalog::TypeExists => Some(SqlState::DUPLICATE_OBJECT),
            Catalog::InvalidEnumDefinition => Some(SqlState::INVALID_OBJECT_DEFINITION),
            Catalog::WrongObjectType => Some(SqlState::WRONG_OBJECT_TYPE),
            Catalog::UnsupportedView
            | Catalog::ColumnUsedByView
            | Catalog::UnsupportedConstraint => Some(SqlState::FEATURE_NOT_SUPPORTED),
            Catalog::InvalidCatalog
            | Catalog::Storage(_)
            | Catalog::Transaction(_)
            | Catalog::PasswordHash => None,
        };
        if let Some(state) = state {
            return Ok(Diagnostic::error(state, catalog.to_string()));
        }
    }

    let report = if error.find::<error::resource::DiskFull>().is_some()
        || error
            .find::<io::Error>()
            .is_some_and(|e| e.kind() == io::ErrorKind::StorageFull)
    {
        Diagnostic::error(SqlState::DISK_FULL, "no space left on device")
    } else {
        Diagnostic::error(SqlState::INTERNAL_ERROR, "internal error")
    };
    Ok(report.with_log_detail(error.to_string()))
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
        StatementTimedOut => (SqlState::QUERY_CANCELED, "statement timeout"),
        Cancelled => (
            SqlState::QUERY_CANCELED,
            "canceling statement due to user request",
        ),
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
    table: &catalog::Relation,
    row: &[values::ScalarValue],
) -> error::Error {
    use crate::RowStoreError;
    let mut diagnostic = match error {
        RowStoreError::NotNull { slot } => {
            let column = String::from_utf8_lossy(&table.codec().columns()[slot].name);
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
            let (slot, constraint) = if tablet == table.leaf().base.tablet {
                let Some(name) = &table.primary_name else {
                    return error.into();
                };
                (table.codec().primary_slot(), name.clone())
            } else {
                let Some(index) = table.index_for_tablet(tablet) else {
                    return error.into();
                };
                let Some(slot) = table
                    .codec()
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
            if let Some(value) = row.get(slot).and_then(|value| value.as_i64().ok().flatten()) {
                let column = String::from_utf8_lossy(&table.codec().columns()[slot].name);
                report.detail = Some(format!("Key ({column})=({value}) already exists."));
            }
            report
        }
        RowStoreError::Engine(error) => return error,
        other => return other.into(),
    };
    diagnostic.schema = Some(table.schema_name.to_string());
    diagnostic.table = Some(table.name.to_string());
    diagnostic.into()
}

pub(crate) fn duplicate_index(table: &catalog::Relation, name: &[u8]) -> error::Error {
    let constraint = String::from_utf8_lossy(name);
    let mut diagnostic = Diagnostic::error(
        SqlState::UNIQUE_VIOLATION,
        format!("could not create unique index \"{constraint}\""),
    );
    diagnostic.schema = Some(table.schema_name.to_string());
    diagnostic.table = Some(table.name.to_string());
    diagnostic.constraint = Some(constraint.into_owned());
    diagnostic.into()
}

pub(crate) fn with_assignment_target(error: error::Error, table: &catalog::Relation) -> error::Error {
    let Some(assignment) = error.downcast_ref::<scalar::AssignmentDiagnostic>() else {
        return error;
    };
    let Some(column) = table
        .codec()
        .columns()
        .iter()
        .find(|c| c.id == assignment.site.column)
    else {
        return error;
    };
    let mut diagnostic = assignment.diagnostic();
    diagnostic.table = Some(table.name.to_string());
    diagnostic.column = Some(String::from_utf8_lossy(&column.name).into_owned());
    if let (AssignmentIssue::TooLong, Some(length)) = (assignment.issue, column.column_type.sql_type.max_chars()) {
        let type_name = match &column.column_type.sql_type {
            declaration if declaration.is_varchar() => Some("character varying"),
            declaration if declaration.is_char() => Some("character"),
            _ => None,
        };
        if let Some(type_name) = type_name {
            diagnostic.message = format!("value too long for type {type_name}({length})");
        }
    }
    diagnostic.into()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state_of(catalog: Catalog) -> SqlState {
        into_diagnostic(catalog.into()).unwrap().state
    }

    #[test]
    fn catalog_errors_map_to_postgresql_states() {
        assert_eq!(state_of(Catalog::DuplicateRole), SqlState::DUPLICATE_OBJECT);
        assert_eq!(state_of(Catalog::UndefinedRole), SqlState::UNDEFINED_OBJECT);
        assert_eq!(state_of(Catalog::UndefinedObject), SqlState::UNDEFINED_OBJECT);
        assert_eq!(state_of(Catalog::AttributeNotFound), SqlState::UNDEFINED_COLUMN);
        assert_eq!(
            state_of(Catalog::DependentPrivileges),
            SqlState::DEPENDENT_OBJECTS_STILL_EXIST
        );
        assert_eq!(
            state_of(Catalog::InsufficientPrivilege),
            SqlState::INSUFFICIENT_PRIVILEGE
        );
        assert_eq!(
            state_of(Catalog::ProtectedCatalog),
            SqlState::INSUFFICIENT_PRIVILEGE
        );
    }
}
