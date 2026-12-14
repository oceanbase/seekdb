// Copyright (c) 2025 OceanBase.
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
//! Convert execution failures to SQL diagnostics at the session boundary.
use crate::session::QueryError as Failure;
use engine::TransactionError as Tx;
use native_catalog::Error as Catalog;
use std::{io, sync::Arc};

/// Errors a consumer can report while receiving a result.
#[derive(Debug)]
pub enum OutputError {
    ChangedResultType,
    InvalidParameters,
    InvalidRow,
    Unsupported,
    Io(io::Error),
}

impl From<io::Error> for OutputError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<OutputError> for Failure {
    fn from(error: OutputError) -> Self {
        match error {
            OutputError::ChangedResultType => Self::ChangedResultType,
            OutputError::InvalidParameters => Self::InvalidParameters,
            OutputError::InvalidRow => Self::InvalidRow,
            OutputError::Unsupported => Self::Unsupported,
            OutputError::Io(error) => error.into(),
        }
    }
}

/// Only diagnostics are safe to send to a client. Log internal failures locally.
#[derive(Debug)]
pub enum QueryError {
    Diagnostic {
        code: &'static str,
        message: String,
        detail: Option<String>,
        hint: Option<String>,
        position: Option<usize>,
        context: Option<String>,
    },
    Output(Arc<io::Error>),
    Internal(String),
}

impl From<OutputError> for QueryError {
    fn from(error: OutputError) -> Self {
        Self::report(error.into())
    }
}

impl QueryError {
    pub(crate) fn report(query: Failure) -> Self {
        let (code, message) = match query {
            Failure::Semantic {
                code,
                message,
                detail,
                hint,
                position,
                context,
            } => {
                return Self::Diagnostic {
                    code,
                    message,
                    detail,
                    hint,
                    position,
                    context,
                }
            }
            Failure::Syntax => ("42601", "invalid SQL"),
            Failure::ChangedRelation => ("0A000", "cached statement references a changed relation"),
            Failure::ChangedResultType => ("0A000", "cached statement cannot change result type"),
            Failure::InvalidParameters => ("08P01", "incorrect statement parameters"),
            Failure::FailedTransaction => ("25P02", "current transaction is aborted"),
            Failure::TooManyParameters => ("54000", "too many statement parameters"),
            Failure::Unsupported => ("0A000", "SQL feature is not supported"),
            Failure::UnknownColumn => ("42703", "column does not exist"),
            Failure::DuplicateColumn => ("42701", "column already exists"),
            Failure::UnknownTable => ("42P01", "table does not exist"),
            Failure::UnknownVariable => ("42704", "unknown configuration parameter"),
            Failure::RowTooLarge => ("54000", "row exceeds the storage size limit"),
            Failure::InvalidRow => ("22000", "invalid row value"),
            Failure::ActiveTransaction => ("25001", "transaction is in progress"),
            Failure::Catalog(ref failure) => match **failure {
                Catalog::IndexExists => ("42P07", "index already exists"),
                Catalog::IndexNotFound => ("42704", "index does not exist"),
                Catalog::TableExists => ("42P07", "table already exists"),
                Catalog::TableNotFound => ("42P01", "table does not exist"),
                Catalog::DatabaseExists => ("42P04", "database already exists"),
                Catalog::DatabaseNotFound => ("3D000", "database does not exist"),
                _ => return Self::Internal(format!("{failure:?}")),
            },
            Failure::Transaction(Tx::InvalidSavepoint) => ("3B001", "savepoint does not exist"),
            Failure::Transaction(Tx::ReadOnly) => ("25006", "transaction is read only"),
            Failure::Transaction(Tx::DuplicateKey { .. }) => ("23505", "duplicate key"),
            Failure::Transaction(Tx::TimedOut) => ("57014", "transaction timeout"),
            Failure::Transaction(Tx::Conflict) | Failure::RowConflict(_) => {
                ("55P03", "row lock conflict")
            }
            Failure::Transaction(Tx::StaleSchema | Tx::StaleWrite) => {
                ("40001", "transaction snapshot was invalidated")
            }
            Failure::Transaction(Tx::Deadlock) => ("40P01", "deadlock detected"),
            Failure::TransactionTimeout => ("57014", "transaction timeout"),
            Failure::StatementTimeout => ("57014", "statement timeout"),
            Failure::Evaluation(_) => match query.evaluation_diagnostic() {
                Some(diagnostic) => diagnostic,
                None => return Self::Internal(format!("{query:?}")),
            },
            Failure::Configuration(failure) => {
                return Self::diagnostic("22023", failure.to_string())
            }
            Failure::Output(failure) => return Self::Output(failure),
            Failure::Storage(failure) => return Self::Internal(format!("{failure:?}")),
            Failure::Tablet(failure) => return Self::Internal(format!("{failure:?}")),
            failure => return Self::Internal(format!("{failure:?}")),
        };
        Self::diagnostic(code, message.to_owned())
    }

    fn diagnostic(code: &'static str, message: String) -> Self {
        Self::Diagnostic {
            code,
            message,
            detail: None,
            hint: None,
            position: None,
            context: None,
        }
    }
}

impl Failure {
    fn evaluation_diagnostic(&self) -> Option<(&'static str, &'static str)> {
        use scalar::{Error as Eval, ExecutionInterruption};
        Some(match self {
            Failure::Evaluation(Eval::Interrupted(ExecutionInterruption::TransactionTimedOut)) => {
                ("57014", "transaction timeout")
            }
            Failure::Evaluation(Eval::Interrupted(ExecutionInterruption::TimedOut)) => {
                ("57014", "statement timeout")
            }
            Failure::Evaluation(Eval::Interrupted(_)) => ("57014", "query canceled"),
            Failure::Evaluation(Eval::Assignment(scalar::AssignmentDiagnostic {
                issue: scalar::AssignmentIssue::OutOfRange,
                ..
            })) => ("22003", "numeric value out of range"),
            Failure::Evaluation(
                Eval::InvalidTemporal
                | Eval::Assignment(scalar::AssignmentDiagnostic {
                    issue: scalar::AssignmentIssue::InvalidDateTime,
                    ..
                }),
            ) => ("22007", "invalid input syntax for type timestamp"),
            Failure::Evaluation(Eval::DataTruncated) => ("22P02", "invalid input syntax"),
            Failure::Evaluation(Eval::DivisionByZero) => ("22012", "division by zero"),
            Failure::Evaluation(
                Eval::Overflow { .. }
                | Eval::UnsignedOverflow { .. }
                | Eval::NegationOverflow
                | Eval::NumericFunctionOverflow
                | Eval::FloatOutOfRange
                | Eval::FloatingOverflow { .. }
                | Eval::SignedSubtractOverflow { .. }
                | Eval::MixedIntegerOverflow { .. },
            ) => ("22003", "numeric value out of range"),
            _ => return None,
        })
    }
}
