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
use native_catalog::Error as Catalog;
use pgwire::error::{ErrorInfo, PgWireError};
use engine::TransactionError as Tx;

use sql::QueryError;

pub(super) fn error(code: &str, message: impl Into<String>) -> PgWireError {
    PgWireError::UserError(Box::new(ErrorInfo::new(
        "ERROR".into(),
        code.into(),
        message.into(),
    )))
}

pub(super) fn worker_error(error: impl std::fmt::Display) -> PgWireError {
    eprintln!("PostgreSQL SQL worker: {error}");
    self::error("XX000", "SQL worker failed")
}

pub(super) fn query_error(query: QueryError) -> PgWireError {
    let (code, message) = match query {
        QueryError::Semantic { code, message, detail, hint, position, context } => {
            let mut info = ErrorInfo::new("ERROR".into(), code.into(), message);
            info.detail = detail;
            info.hint = hint;
            info.position = position.map(|value| value.to_string());
            info.where_context = context;
            return PgWireError::UserError(Box::new(info));
        }
        QueryError::Syntax => ("42601", "invalid SQL"),
        QueryError::ChangedRelation => ("0A000", "cached statement references a changed relation"),
        QueryError::ChangedResultType => ("0A000", "cached statement cannot change result type"),
        QueryError::InvalidParameters => ("08P01", "incorrect statement parameters"),
        QueryError::FailedTransaction => ("25P02", "current transaction is aborted"),
        QueryError::TooManyParameters => ("54000", "too many statement parameters"),
        QueryError::Unsupported => ("0A000", "SQL feature is not supported"),
        QueryError::UnknownColumn => ("42703", "column does not exist"),
        QueryError::DuplicateColumn => ("42701", "column already exists"),
        QueryError::UnknownTable => ("42P01", "table does not exist"),
        QueryError::UnknownVariable => ("42704", "unknown configuration parameter"),
        QueryError::RowTooLarge => ("54000", "row exceeds the storage size limit"),
        QueryError::InvalidRow => ("22000", "invalid row value"),
        QueryError::ActiveTransaction => ("25001", "transaction is in progress"),
        QueryError::Catalog(ref failure) => match **failure {
            Catalog::IndexExists => ("42P07", "index already exists"),
            Catalog::IndexNotFound => ("42704", "index does not exist"),
            Catalog::TableExists => ("42P07", "table already exists"),
            Catalog::TableNotFound => ("42P01", "table does not exist"),
            Catalog::DatabaseExists => ("42P04", "database already exists"),
            Catalog::DatabaseNotFound => ("3D000", "database does not exist"),
            _ => return worker_error(format_args!("{failure:?}")),
        },
        QueryError::Transaction(Tx::InvalidSavepoint) => ("3B001", "savepoint does not exist"),
        QueryError::Transaction(Tx::ReadOnly) => ("25006", "transaction is read only"),
        QueryError::Transaction(Tx::DuplicateKey { .. }) => ("23505", "duplicate key"),
        QueryError::Transaction(Tx::TimedOut) => ("57014", "transaction timeout"),
        QueryError::Transaction(Tx::Conflict) | QueryError::RowConflict(_) => {
            ("55P03", "row lock conflict")
        }
        QueryError::Transaction(Tx::StaleSchema | Tx::StaleWrite) => {
            ("40001", "transaction snapshot was invalidated")
        }
        QueryError::Transaction(Tx::Deadlock) => ("40P01", "deadlock detected"),
        QueryError::Evaluation(Eval::Interrupted(ExecutionInterruption::TransactionTimedOut)) => {
            ("57014", "transaction timeout")
        }
        QueryError::Evaluation(Eval::Interrupted(ExecutionInterruption::TimedOut)) => {
            ("57014", "statement timeout")
        }
        QueryError::Evaluation(Eval::Interrupted(_)) => ("57014", "query canceled"),
        QueryError::Evaluation(Eval::Assignment(scalar::AssignmentDiagnostic {
            issue: scalar::AssignmentIssue::OutOfRange, ..
        })) => ("22003", "numeric value out of range"),
        QueryError::Evaluation(Eval::InvalidTemporal | Eval::Assignment(scalar::AssignmentDiagnostic {
            issue: scalar::AssignmentIssue::InvalidDateTime, ..
        })) => ("22007", "invalid input syntax for type timestamp"),
        QueryError::Evaluation(Eval::DataTruncated) => ("22P02", "invalid input syntax"),
        QueryError::Evaluation(Eval::DivisionByZero) => ("22012", "division by zero"),
        QueryError::Evaluation(
            Eval::Overflow { .. }
            | Eval::UnsignedOverflow { .. }
            | Eval::NegationOverflow
            | Eval::NumericFunctionOverflow
            | Eval::FloatOutOfRange
            | Eval::FloatingOverflow { .. }
            | Eval::SignedSubtractOverflow { .. }
            | Eval::MixedIntegerOverflow { .. },
        ) => ("22003", "numeric value out of range"),
        QueryError::Configuration(failure) => return error("22023", failure.to_string()),
        QueryError::Output(failure) => {
            return PgWireError::IoError(std::io::Error::new(failure.kind(), failure))
        }
        QueryError::Storage(failure) => return worker_error(format_args!("{failure:?}")),
        QueryError::Tablet(failure) => return worker_error(format_args!("{failure:?}")),
        failure => return worker_error(format_args!("{failure:?}")),
    };
    error(code, message)
}
