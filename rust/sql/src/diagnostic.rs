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

use engine::TransactionError as Tx;
use error::transaction::Failure as TxFailure;
use native_catalog::Error as Catalog;
use scalar::{AssignmentIssue, DecimalError, Error as Eval};
use sql_error::{Diagnostic, SqlState};

use crate::QueryError;

impl From<crate::statement::SyntaxError> for QueryError {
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
        Self::Diagnostic(Box::new(diagnostic))
    }
}

impl QueryError {
    pub(crate) fn diagnosed(state: SqlState, message: impl Into<String>) -> Self {
        Self::Diagnostic(Box::new(Diagnostic::error(state, message)))
    }

    /// Convert after statement rollback and retry decisions. Output failures
    /// belong to the connection and cannot be sent as SQL errors.
    pub fn into_diagnostic(self) -> Result<Diagnostic, io::Error> {
        let (state, message) = match self {
            Self::Output(error) => return Err(io::Error::new(error.kind(), error)),
            Self::Diagnostic(diagnostic) => return Ok(*diagnostic),
            Self::Evaluation(error) => return Ok(evaluation(error)),
            Self::Syntax => (SqlState::SYNTAX_ERROR, "invalid SQL"),
            Self::ChangedRelation => (
                SqlState::FEATURE_NOT_SUPPORTED,
                "cached statement references a changed relation",
            ),
            Self::ChangedResultType => (
                SqlState::FEATURE_NOT_SUPPORTED,
                "cached statement cannot change result type",
            ),
            Self::InvalidParameters => (
                SqlState::PROTOCOL_VIOLATION,
                "incorrect statement parameters",
            ),
            Self::FailedTransaction => (
                SqlState::IN_FAILED_SQL_TRANSACTION,
                "current transaction is aborted",
            ),
            Self::TooManyParameters => (
                SqlState::PROGRAM_LIMIT_EXCEEDED,
                "too many statement parameters",
            ),
            Self::Unsupported => (
                SqlState::FEATURE_NOT_SUPPORTED,
                "SQL feature is not supported",
            ),
            Self::UnknownColumn => (SqlState::UNDEFINED_COLUMN, "column does not exist"),
            Self::DuplicateColumn => (SqlState::DUPLICATE_COLUMN, "column already exists"),
            Self::UnknownTable => (SqlState::UNDEFINED_TABLE, "table does not exist"),
            Self::UnknownVariable => (
                SqlState::UNDEFINED_OBJECT,
                "unknown configuration parameter",
            ),
            Self::RowTooLarge => (
                SqlState::PROGRAM_LIMIT_EXCEEDED,
                "row exceeds the storage size limit",
            ),
            Self::InvalidRow => (SqlState::DATA_EXCEPTION, "invalid row value"),
            Self::ActiveTransaction => (
                SqlState::ACTIVE_SQL_TRANSACTION,
                "transaction is in progress",
            ),
            Self::Catalog(ref failure) => match **failure {
                Catalog::IndexExists => (SqlState::DUPLICATE_TABLE, "index already exists"),
                Catalog::IndexNotFound => (SqlState::UNDEFINED_OBJECT, "index does not exist"),
                Catalog::TableExists => (SqlState::DUPLICATE_TABLE, "table already exists"),
                Catalog::TableNotFound => (SqlState::UNDEFINED_TABLE, "table does not exist"),
                Catalog::DatabaseExists => {
                    (SqlState::DUPLICATE_DATABASE, "database already exists")
                }
                Catalog::DatabaseNotFound => {
                    (SqlState::INVALID_CATALOG_NAME, "database does not exist")
                }
                Catalog::InvalidCatalog | Catalog::Transaction(_) | Catalog::Tablet(_) => {
                    return Ok(internal(failure))
                }
            },
            Self::Transaction(Tx::Outcome(TxFailure::InvalidSavepoint)) => (
                SqlState::INVALID_SAVEPOINT_SPECIFICATION,
                "savepoint does not exist",
            ),
            Self::Transaction(Tx::Outcome(TxFailure::ReadOnly)) => (
                SqlState::READ_ONLY_SQL_TRANSACTION,
                "transaction is read only",
            ),
            Self::Transaction(Tx::Outcome(TxFailure::DuplicateKey { .. })) => {
                (SqlState::UNIQUE_VIOLATION, "duplicate key")
            }
            Self::Transaction(Tx::Outcome(TxFailure::TimedOut)) => (SqlState::QUERY_CANCELED, "transaction timeout"),
            Self::Transaction(Tx::Outcome(TxFailure::Conflict)) | Self::RowConflict(_) => {
                (SqlState::LOCK_NOT_AVAILABLE, "row lock conflict")
            }
            Self::Transaction(Tx::Outcome(TxFailure::StaleSchema | TxFailure::StaleWrite)) => (
                SqlState::SERIALIZATION_FAILURE,
                "transaction snapshot was invalidated",
            ),
            Self::Transaction(Tx::Outcome(TxFailure::Deadlock)) => (SqlState::DEADLOCK_DETECTED, "deadlock detected"),
            Self::TransactionTimeout => (SqlState::QUERY_CANCELED, "transaction timeout"),
            Self::StatementTimeout => (SqlState::QUERY_CANCELED, "statement timeout"),
            Self::Cancelled => (SqlState::QUERY_CANCELED, "query canceled"),
            Self::Configuration(error) if error.kind() == io::ErrorKind::InvalidInput => {
                return Ok(Diagnostic::error(
                    SqlState::INVALID_PARAMETER_VALUE,
                    error.to_string(),
                ))
            }
            // A publication failure can wrap a disk error after the commit
            // decision. The client needs to know that the outcome is uncertain.
            Self::Transaction(Tx::Outcome(TxFailure::CommitUnknown)) => return Ok(commit_unknown(Tx::Outcome(TxFailure::CommitUnknown))),
            Self::Storage(error) if matches!(*error, engine::Error::CommitUnknown(_)) => {
                return Ok(commit_unknown(error))
            }
            Self::Tablet(error) if matches!(*error, engine::TabletError::CommitUnknown(_)) => {
                return Ok(commit_unknown(error))
            }
            Self::Configuration(error) => return Ok(storage_failure(error.as_ref())),
            Self::Storage(error) => return Ok(storage_failure(error.as_ref())),
            Self::Tablet(error) => return Ok(storage_failure(error.as_ref())),
            Self::Transaction(error) => return Ok(storage_failure(&error)),
        };
        Ok(Diagnostic::error(state, message))
    }
}

fn commit_unknown(error: impl std::fmt::Display) -> Diagnostic {
    eprintln!("SQL commit failed: {error}");
    Diagnostic::error(
        SqlState::STATEMENT_COMPLETION_UNKNOWN,
        "transaction commit outcome is unknown",
    )
}

fn storage_failure(error: &(dyn std::error::Error + 'static)) -> Diagnostic {
    let mut cause = Some(error);
    while let Some(failure) = cause {
        if failure.is::<error::resource::DiskFull>() || failure
            .downcast_ref::<io::Error>()
            .is_some_and(|e| e.kind() == io::ErrorKind::StorageFull)
        {
            eprintln!("SQL storage failure: {error}");
            return Diagnostic::error(SqlState::DISK_FULL, "no space left on device");
        }
        cause = failure.source();
    }
    internal(error)
}

fn internal(error: impl std::fmt::Display) -> Diagnostic {
    eprintln!("SQL execution failed: {error}");
    Diagnostic::error(SqlState::INTERNAL_ERROR, "internal error")
}

fn evaluation(error: Eval) -> Diagnostic {
    let (state, message) = match error {
        Eval::DivisionByZero | Eval::Decimal(DecimalError::DivisionByZero) => {
            (SqlState::DIVISION_BY_ZERO, "division by zero")
        }
        Eval::Overflow { .. }
        | Eval::UnsignedOverflow { .. }
        | Eval::SignedSubtractOverflow { .. }
        | Eval::MixedIntegerOverflow { .. }
        | Eval::FloatingOverflow { .. }
        | Eval::NegationOverflow
        | Eval::NumericFunctionOverflow
        | Eval::BitDivisionOutOfRange
        | Eval::FloatOutOfRange
        | Eval::IntegerDomainOutOfRange
        | Eval::SignedOutOfRange { .. }
        | Eval::UnsignedOutOfRange { .. }
        | Eval::Decimal(DecimalError::OutOfRange | DecimalError::FloatingSourceOutOfRange)
        | Eval::Assignment(scalar::AssignmentDiagnostic {
            issue: AssignmentIssue::OutOfRange,
            ..
        }) => (
            SqlState::NUMERIC_VALUE_OUT_OF_RANGE,
            "numeric value out of range",
        ),
        Eval::StringTooLong
        | Eval::ValueTooLong
        | Eval::Assignment(scalar::AssignmentDiagnostic {
            issue: AssignmentIssue::TooLong,
            ..
        }) => (SqlState::STRING_DATA_RIGHT_TRUNCATION, "value too long"),
        Eval::InvalidTemporal
        | Eval::Assignment(scalar::AssignmentDiagnostic {
            issue: AssignmentIssue::InvalidDateTime,
            ..
        }) => (SqlState::INVALID_DATETIME_FORMAT, "invalid date or time"),
        Eval::Decimal(DecimalError::InvalidLiteral) => (
            SqlState::INVALID_TEXT_REPRESENTATION,
            "invalid input syntax for type numeric",
        ),
        Eval::DataTruncated => (SqlState::DATA_EXCEPTION, "data truncated"),
        Eval::SubqueryCardinality => (
            SqlState::CARDINALITY_VIOLATION,
            "more than one row returned by a subquery used as an expression",
        ),
        Eval::SpillMemory => (SqlState::OUT_OF_MEMORY, "query memory limit exceeded"),
        Eval::SpillIo(io::ErrorKind::StorageFull) => {
            (SqlState::DISK_FULL, "no space left on device")
        }
        Eval::ProgramLimit | Eval::SpillLimit => (
            SqlState::PROGRAM_LIMIT_EXCEEDED,
            "query resource limit exceeded",
        ),
        _ => return internal(format_args!("expression evaluation: {error:?}")),
    };
    Diagnostic::error(state, message)
}

impl QueryError {
    pub(crate) fn write_failure(
        error: crate::RowStoreError,
        table: &crate::Table,
        row: &[row_data::Value],
    ) -> Self {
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
        Self::Diagnostic(Box::new(diagnostic))
    }

    pub(crate) fn duplicate_index(table: &crate::Table, name: &[u8]) -> Self {
        let constraint = String::from_utf8_lossy(name);
        let mut diagnostic = Diagnostic::error(
            SqlState::UNIQUE_VIOLATION,
            format!("could not create unique index \"{constraint}\""),
        );
        diagnostic.schema = Some("public".into());
        diagnostic.table = Some(table.name.to_string());
        diagnostic.constraint = Some(constraint.into_owned());
        Self::Diagnostic(Box::new(diagnostic))
    }

    pub(crate) fn with_assignment_target(self, table: &crate::Table) -> Self {
        use sql_types::column::ScalarType;
        let Self::Evaluation(Eval::Assignment(assignment)) = self else {
            return self;
        };
        let Some(column) = table
            .columns()
            .iter()
            .find(|c| c.id == assignment.site.column)
        else {
            return self;
        };
        let mut diagnostic = evaluation(Eval::Assignment(assignment));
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
        Self::Diagnostic(Box::new(diagnostic))
    }
}
